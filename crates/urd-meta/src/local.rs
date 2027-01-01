//! The store on disk: the rules over a `redb` database in one file, reached through the
//! environment.
//!
//! # How it works
//!
//! One task, the committer, applies every transaction. [`LocalMeta::txn`] validates the
//! transaction and queues it; the committer takes every transaction that waits in the queue,
//! in order, applies them one after the other inside one `redb` write transaction, and
//! commits it in two phases with immediate durability: `redb` returns once the commit is on
//! the disk. Then it answers each transaction of the group. A group in which nothing was
//! written isn't committed at all: the state its answers rest on is already durable.
//!
//! Reads run in `redb` read transactions, beside the committer. A read sees the last commit
//! `redb` made visible, and answers once the committer knows that commit to be durable.
//!
//! Any error of the disk or of `redb` poisons the store: every later call fails, and nothing
//! more is written, until it is opened again.
//!
//! # Deferring durability to a barrier
//!
//! A store opened with [`LocalOptions::defer`] answers a transaction once it is **applied**:
//! the committer commits each group with `redb`'s `Durability::None`, which writes no header
//! and syncs nothing, and answers. Every later read and condition sees it, as if it were
//! durable; none of it is promised to the disk yet. [`LocalMeta::barrier`] makes every
//! transaction answered before it durable: one commit with immediate durability, in two
//! phases as above, which holds every commit held back since the last one, together with
//! the transactions that wait with the barrier. A barrier with nothing held back commits
//! nothing. [`LocalMeta::close`] makes what is held back durable too, in the close's own
//! commit, or fails.
//!
//! So after a power cut the store is as its last durable commit left it, or as the one in
//! flight would have: never a part of what was held back. `redb` allows `Durability::None`
//! only to a database that one process writes, which a store's file is: its user holds it
//! alone, as a repository's lock does.
//!
//! `redb` frees no page of the durable state that a commit held back replaces until the next
//! durable commit: a power cut goes back to those pages. (A page that only commits held back
//! wrote, it reuses at once.) So the file grows by as much of the durable state as the
//! session rewrites, up to all of it, and a long session makes a barrier now and then, which
//! frees those pages again. An error of the disk poisons the store as before; what it held
//! back is then lost, and its close says so.
//!
//! # Reading only
//!
//! Opening a store for writing writes to its file and syncs it: `redb` marks the file as in
//! use, so that a crash leaves it marked and the next open repairs it, and a close that
//! ends cleanly records the state of its allocator and clears the mark. A command that only
//! reads needs none of that. [`LocalMeta::open_reading`] opens a store that was closed
//! cleanly without writing a byte or syncing anything, and refuses every transaction with
//! [`MetaError::ReadOnly`]. A store that a crash left marked needs its repair: then it does
//! not open for reading, and the caller opens it with [`LocalMeta::open`], which repairs it.
//!
//! # The file
//!
//! The store is one file, [`LOCAL_FILE`], in the directory it is given. A new store is made
//! whole under another name, then renamed into place: a file with the store's name is always
//! a store. Inside, one `redb` table holds the entries, each value prefixed by its version,
//! and another the state: the revision, the format of the file, and `placed`.
//!
//! **`placed`** says that the store's name is durable. Before the rename, the making syncs
//! the entries of the directories above the store's: that of the store's directory in its
//! parent, whoever made it, and those of the directories it made. Every version of this code
//! has done so, so a file found under the store's name has them durable. The rename itself
//! is durable once the store's directory is synced after it; only then is `placed` written,
//! in a transaction of its own. A store whose name is not yet durable can be found under it
//! all the same: a power cut may still undo the rename, and with it every transaction
//! committed in the file. So an opening for writing that finds no `placed` (the sync after
//! the rename failed, or the process stopped before `placed`, or the store was made before
//! `placed` existed) syncs the store's directory, writes `placed` durably, and only then
//! answers anything: once in the life of a store. An opening that finds it syncs no
//! directory and writes nothing more than before. An opening for reading never writes
//! `placed`: nothing it answers is a write, so whether a power cut can undo the store is not
//! its concern, and it leaves the store as it found it, for the next opening for writing.
//!
//! `placed` is no change of format: a version that does not know it reads only the keys of
//! the state it knows, and leaves the others as they are.

mod activity;
mod group;
#[cfg(test)]
mod tests;

use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use redb::{
    Builder, Database, DatabaseError, Durability, ReadOnlyDatabase, ReadOnlyTable, ReadTransaction,
    ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction,
};
use tokio::sync::{Notify, RwLock, mpsc, oneshot};
use urd_env::{Env, File, Fs, OpenOptions};

use crate::MetaBackend;
use crate::backend::{FileStorage, Gate};
use crate::bug::Breaks;
#[cfg(feature = "bugs")]
use crate::bug::Bug;
use crate::error::MetaError;
use crate::machine::{self, Table, View};
use crate::read::{Entry, KeyRange, Read};
use crate::txn::{Key, Limits, Outcome, Txn};

use activity::Counts;
pub use activity::{Activity, CommitterDoing};
pub use group::{Feed, GroupState, LoggedAnswers, Picture};
use group::{Install, Logged, LoggedAnswer, PictureAnswer};

/// The name of the store's file in its directory.
pub const LOCAL_FILE: &str = "meta.redb";

/// The name of a new store's file while it is being made.
const NEW_FILE: &str = "meta.redb.new";

/// The entries: each key, with its version as 8 big-endian bytes followed by its value.
const ENTRIES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("entries");
/// The revision and the format of the file, and whether its name is durable.
const STATE: TableDefinition<&str, u64> = TableDefinition::new("state");
const FORMAT_KEY: &str = "format";
const REVISION_KEY: &str = "revision";
/// There once the store's name is durable: see the module documentation. Its value, 1, is
/// never read.
const PLACED_KEY: &str = "placed";
/// The format this code writes and reads.
const FORMAT: u64 = 1;

/// The options of a [`LocalMeta`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalOptions {
    /// The limits of a transaction.
    pub limits: Limits,
    /// The bytes of the file `redb` may keep in memory. 32 MiB by default.
    pub cache_bytes: usize,
    /// The most transactions grouped into one commit. 256 by default.
    pub max_group_txns: usize,
    /// The size, as [`Txn::size`] counts it, past which a group takes no more transactions.
    /// 16 MiB by default.
    pub max_group_bytes: usize,
    /// Whether the store defers durability to a barrier: a transaction is answered once it
    /// is applied, seen by every later read, and made durable by [`LocalMeta::barrier`] or
    /// the close (see [`LocalMeta`]). Off by default: every transaction is answered once
    /// durable.
    ///
    /// Safe only for a store that one process uses alone, as `redb` requires and as the lock
    /// of a repository ensures: another process would see what no power cut spares.
    pub defer: bool,
}

impl Default for LocalOptions {
    fn default() -> Self {
        Self {
            limits: Limits::default(),
            cache_bytes: 32 << 20,
            max_group_txns: 256,
            max_group_bytes: 16 << 20,
            defer: false,
        }
    }
}

/// The store on disk: the rules over a `redb` database in one file, reached through the
/// environment `E`, so that it runs alike on a real disk and in the simulation.
///
/// Transactions that wait together are grouped into one commit, and each is answered once
/// that commit is durable. After any error of the disk the store is **poisoned**: every later
/// call fails with [`MetaError::Poisoned`], and nothing more is written, until it is opened
/// again.
///
/// **A store that defers durability** ([`LocalOptions::defer`]) answers each transaction
/// once its group is applied, with no sync: every later read and condition sees it, as if it
/// were durable, but a power cut loses it. [`LocalMeta::barrier`] makes every transaction
/// answered before it durable, in one commit of two phases (two syncs, none if nothing is
/// held back), and the close does the same in its own commit. After a power cut the store is
/// as the last barrier left it, or as the one in flight would have: all that a barrier holds
/// or none of it. `redb` keeps every page of the durable state that a commit held back
/// replaces until the next durable commit, so the file grows by as much of the store as a
/// session rewrites: a long session makes a barrier now and then.
///
/// Clones share one store. One store at a time may use a directory: open it again only after
/// [`LocalMeta::close`], or once every clone is dropped.
///
/// Dropping the last clone without closing touches no file, as a crash would: the next open
/// finds every answered transaction, and repairs the rest; in a store that defers, it finds
/// the last barrier.
#[derive(Clone)]
pub struct LocalMeta<E: Env> {
    shared: Arc<Shared<E>>,
}

struct Shared<E> {
    env: E,
    limits: Limits,
    /// Whether the store was opened for writing: a store opened for reading has no
    /// committer, and refuses every transaction.
    writable: bool,
    queue: mpsc::UnboundedSender<Msg>,
    db: Arc<RwLock<Option<Db>>>,
    status: Arc<Status>,
    settled: Arc<Settled>,
    breaks: Breaks,
    /// What the committer and the reads are doing.
    counts: Arc<Counts>,
}

/// The largest revision whose commit has returned: durable, or in a store that defers,
/// applied. The committer's blocking work for it has returned.
///
/// Not a `tokio::sync::watch`: that channel spreads its waiters over several queues chosen at
/// random, from a generator tokio seeds differently in every runtime, so the order in which
/// they wake would differ between two runs of one simulation.
#[derive(Debug)]
struct Settled {
    revision: AtomicU64,
    /// Set when the committer stops: no later revision will be known durable.
    stopped: AtomicBool,
    changed: Notify,
}

impl Settled {
    fn new(revision: u64) -> Self {
        Self {
            revision: AtomicU64::new(revision),
            stopped: AtomicBool::new(false),
            changed: Notify::new(),
        }
    }

    fn advance(&self, revision: u64) {
        self.revision.fetch_max(revision, Ordering::SeqCst);
        self.changed.notify_waiters();
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.changed.notify_waiters();
    }

    /// Waits until `revision` is settled. False if the committer stopped first.
    async fn reach(&self, revision: u64) -> bool {
        loop {
            let mut changed = pin!(self.changed.notified());
            // Registered before the checks, so that no change between them is missed.
            changed.as_mut().enable();
            if self.revision.load(Ordering::SeqCst) >= revision {
                return true;
            }
            if self.stopped.load(Ordering::SeqCst) {
                return false;
            }
            changed.await;
        }
    }
}

/// A request to the committer.
enum Msg {
    Txn(Txn, Answer),
    /// Entries of a replicated group's log, each with its valid transaction or why it is not
    /// valid, and the group's record to write in the same commit.
    Logged(Logged, LoggedAnswer),
    /// Make durable every transaction answered before, and say so.
    Barrier(Done),
    /// Make durable every transaction answered before, then picture the state.
    Picture(PictureAnswer),
    /// Replace the whole state.
    Install(Box<Install>),
    /// Answer what was queued before, refuse the rest, and stop.
    Close(oneshot::Sender<()>),
}

impl Msg {
    /// Refuses the request: the store closed.
    fn refuse(self, closing: &mut Vec<oneshot::Sender<()>>) {
        let closed = MetaError::Closed;
        match self {
            Self::Txn(_, answer) => drop(answer.send(Err(closed))),
            Self::Logged(_, answer) => drop(answer.send(Err(closed))),
            Self::Barrier(done) => drop(done.send(Err(closed))),
            Self::Picture(answer) => drop(answer.send(Err(closed))),
            Self::Install(install) => drop(install.done.send(Err(closed))),
            Self::Close(ack) => closing.push(ack),
        }
    }
}

type Answer = oneshot::Sender<Result<Outcome, MetaError>>;

/// A transaction of a group, or a batch of a log's entries, waiting for its commit.
enum Pending {
    Txn(Txn, Answer),
    Logged(Logged, LoggedAnswer),
}

impl Pending {
    /// What to apply, and where its answer goes.
    fn split(self) -> (Work, Reply) {
        match self {
            Self::Txn(txn, answer) => (Work::Txn(txn), Reply::Txn(answer)),
            Self::Logged(logged, answer) => (Work::Logged(logged), Reply::Logged(answer)),
        }
    }

    fn size(&self) -> usize {
        match self {
            Self::Txn(txn, _) => txn.size(),
            Self::Logged(logged, _) => logged.size(),
        }
    }
}

/// What a group applies.
enum Work {
    Txn(Txn),
    Logged(Logged),
}

/// What applying a [`Work`] answered.
#[derive(Clone, Debug)]
enum Answered {
    Txn(Result<Outcome, MetaError>),
    Logged(LoggedAnswers),
}

impl Answered {
    /// The revisions it committed at.
    fn revisions(&self) -> impl Iterator<Item = u64> + '_ {
        let one = match self {
            Self::Txn(Ok(Outcome::Committed { revision })) => Some(*revision),
            Self::Txn(_) | Self::Logged(_) => None,
        };
        let logged = match self {
            Self::Logged(answers) => answers.as_slice(),
            Self::Txn(_) => &[],
        };
        one.into_iter()
            .chain(logged.iter().filter_map(|answer| match answer {
                Some(Ok(Outcome::Committed { revision })) => Some(*revision),
                _ => None,
            }))
    }
}

/// Where the answer to a [`Work`] goes.
enum Reply {
    Txn(Answer),
    Logged(LoggedAnswer),
}

impl Reply {
    fn send(self, answered: Result<Answered, MetaError>) {
        match self {
            Self::Txn(answer) => drop(answer.send(match answered {
                Ok(Answered::Txn(outcome)) => outcome,
                Ok(Answered::Logged(_)) => Err(MetaError::Internal("a log's answer".to_owned())),
                Err(error) => Err(error),
            })),
            Self::Logged(answer) => drop(answer.send(match answered {
                Ok(Answered::Logged(answers)) => Ok(answers),
                Ok(Answered::Txn(_)) => Err(MetaError::Internal("a plain answer".to_owned())),
                Err(error) => Err(error),
            })),
        }
    }
}

/// The answer to a barrier.
type Done = oneshot::Sender<Result<(), MetaError>>;

/// Whether the store was closed or poisoned, and whether it holds back transactions.
#[derive(Debug, Default)]
struct Status {
    closed: AtomicBool,
    poisoned: AtomicBool,
    /// Whether a commit held back was made since the last durable one: in a store that
    /// defers, transactions are answered that no durable commit holds yet.
    held: AtomicBool,
}

impl Status {
    fn check(&self) -> Result<(), MetaError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(MetaError::Closed);
        }
        if self.poisoned.load(Ordering::SeqCst) {
            return Err(MetaError::Poisoned);
        }
        Ok(())
    }

    /// Poisons the store if `error` came from the disk or the storage engine.
    fn note(&self, error: &MetaError) {
        if !matches!(
            error,
            MetaError::Invalid(_)
                | MetaError::ReadOnly
                | MetaError::Closed
                | MetaError::RevisionExhausted
        ) {
            self.poisoned.store(true, Ordering::SeqCst);
        }
    }
}

/// The open database. Dropping it shuts the gate of its storage first, so that `redb`'s own
/// drop touches no file; only [`Db::close`] closes it on the disk.
struct Db {
    // Fields drop in order: the gate shuts before the database drops.
    shut: ShutOnDrop,
    database: Handle,
}

/// The database, open for writing or for reading only.
enum Handle {
    Writer(Database),
    Reader(ReadOnlyDatabase),
}

impl Handle {
    fn begin_read(&self) -> Result<ReadTransaction, redb::TransactionError> {
        match self {
            Self::Writer(database) => database.begin_read(),
            Self::Reader(database) => database.begin_read(),
        }
    }

    /// The database, if it is open for writing.
    fn writer(&self) -> Result<&Database, MetaError> {
        match self {
            Self::Writer(database) => Ok(database),
            Self::Reader(_) => Err(MetaError::ReadOnly),
        }
    }
}

struct ShutOnDrop(Gate);

impl Drop for ShutOnDrop {
    fn drop(&mut self) {
        self.0.shut();
    }
}

impl Db {
    /// The database over `file`.
    fn start(file: impl File, cache_bytes: usize) -> Result<Self, MetaError> {
        let gate = Gate::default();
        let storage = FileStorage::new(file, gate.clone());
        let database = Builder::new()
            .set_cache_size(cache_bytes)
            .create_with_backend(storage)
            .map_err(engine)?;
        Ok(Self {
            shut: ShutOnDrop(gate),
            database: Handle::Writer(database),
        })
    }

    /// The database over `file`, for reading only: `None` if it needs a repair, which only
    /// an open for writing makes. Writes nothing to `file`, and syncs nothing.
    fn start_reading(file: impl File, cache_bytes: usize) -> Result<Option<Self>, MetaError> {
        let gate = Gate::default();
        let storage = FileStorage::new(file, gate.clone());
        let opened = Builder::new()
            .set_cache_size(cache_bytes)
            .open_read_only_with_backend(storage);
        match opened {
            Ok(database) => Ok(Some(Self {
                shut: ShutOnDrop(gate),
                database: Handle::Reader(database),
            })),
            // How `redb` says that a crash left the file to repair.
            Err(DatabaseError::RepairAborted) => Ok(None),
            Err(error) => Err(engine(error)),
        }
    }

    /// Closes the database cleanly, on the disk: for reading only, without a write.
    fn close(self) -> Result<(), MetaError> {
        let Self { shut, database } = self;
        let closed = match database {
            Handle::Writer(database) => database.close().map_err(engine),
            Handle::Reader(database) => database.close().map_err(engine),
        };
        drop(shut);
        closed
    }
}

impl<E: Env> LocalMeta<E> {
    /// Opens the store in the directory `dir`, making the directory and the store if they
    /// are missing.
    ///
    /// When it makes a store, it first makes durable the entry of `dir` in its parent,
    /// whoever made `dir`, and the entries of the directories it made itself for `dir`; only
    /// then does the store get its name, which a sync of `dir` makes durable. So a store
    /// found under its name has a durable directory. A directory above the parent of `dir`
    /// that an earlier attempt made, and that the attempt failed before making durable, is
    /// not synced by the next: a caller that needs it makes its directories itself. A
    /// relative `dir` whose parent is the working directory, or the root, has no parent to
    /// sync: give an absolute path.
    ///
    /// The store records in its file that its name is durable. If it does not say so (the
    /// sync of `dir` after the rename failed, or the store was made by a version that did
    /// not record it), the opening syncs `dir` and records it, durably, before it returns:
    /// so every transaction it answers survives a power cut. Otherwise it syncs no
    /// directory.
    ///
    /// # Errors
    ///
    /// [`MetaError::Io`] if the disk fails, [`MetaError::Corrupt`] if the file isn't a store
    /// this code can read.
    pub async fn open(env: E, dir: &Path, options: LocalOptions) -> Result<Self, MetaError> {
        Self::open_with(env, dir, options, Breaks::default()).await
    }

    /// Opens the store as [`LocalMeta::open`] does, with the deliberate bug `bug`, for the
    /// tests that check that the trial catches it (feature `bugs`, for tests only).
    ///
    /// # Errors
    ///
    /// As [`LocalMeta::open`].
    #[cfg(feature = "bugs")]
    pub async fn open_with_bug(
        env: E,
        dir: &Path,
        options: LocalOptions,
        bug: Bug,
    ) -> Result<Self, MetaError> {
        Self::open_with(env, dir, options, bug.into()).await
    }

    async fn open_with(
        env: E,
        dir: &Path,
        options: LocalOptions,
        breaks: Breaks,
    ) -> Result<Self, MetaError> {
        let cache_bytes = options.cache_bytes;
        let (fs, dir) = (env.fs().clone(), dir.to_path_buf());
        let (db, revision) = env
            .blocking(move || {
                let made = make_if_missing(&fs, &dir, cache_bytes)?;
                if made {
                    put_in_place(&fs, &dir)?;
                }
                let (db, state) = open_db(&fs, &dir.join(LOCAL_FILE), cache_bytes)?;
                if !state.placed {
                    // A store just made had its directory synced after the rename.
                    if !made {
                        fs.sync_dir(&dir).map_err(disk)?;
                    }
                    place(db.database.writer()?)?;
                }
                Ok::<_, MetaError>((db, state.revision))
            })
            .await?;
        Ok(Self::started(env, db, revision, &options, breaks))
    }

    /// Opens the store in the directory `dir` for reading only, if it was closed cleanly:
    /// writes nothing and syncs nothing, and refuses every transaction with
    /// [`MetaError::ReadOnly`]. `None` if there is no store in `dir`, or if a crash left it
    /// to repair: then [`LocalMeta::open`] makes it, or repairs it.
    ///
    /// A store that does not record that its name is durable (see [`LocalMeta::open`]) opens
    /// and reads as any other: nothing a reader answers is a write, so whether a power cut
    /// may still undo the store is not its concern. It leaves the store as it found it, and
    /// the next opening for writing makes the name durable.
    ///
    /// # Errors
    ///
    /// [`MetaError::Io`] if the disk fails, [`MetaError::Corrupt`] if the file isn't a store
    /// this code can read.
    pub async fn open_reading(
        env: E,
        dir: &Path,
        options: LocalOptions,
    ) -> Result<Option<Self>, MetaError> {
        let cache_bytes = options.cache_bytes;
        let (fs, path) = (env.fs().clone(), dir.join(LOCAL_FILE));
        let opened = env
            .blocking(move || {
                let file = match fs.open(&path, &OpenOptions::read_only()) {
                    Ok(file) => file,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(disk(error)),
                };
                let Some(db) = Db::start_reading(file, cache_bytes)? else {
                    return Ok(None);
                };
                let revision = check_format(&db.database)?.revision;
                Ok(Some((db, revision)))
            })
            .await?;
        Ok(opened
            .map(|(db, revision)| Self::started(env, db, revision, &options, Breaks::default())))
    }

    /// The store over `db`, at `revision`: with a committer if `db` is open for writing.
    fn started(env: E, db: Db, revision: u64, options: &LocalOptions, breaks: Breaks) -> Self {
        let writable = matches!(db.database, Handle::Writer(_));
        let db = Arc::new(RwLock::new(Some(db)));
        let status = Arc::new(Status::default());
        let (queue, inbox) = mpsc::unbounded_channel();
        let settled = Arc::new(Settled::new(revision));
        let counts = Arc::new(Counts::new(if writable {
            CommitterDoing::Idle
        } else {
            CommitterDoing::Stopped
        }));
        if writable {
            let committer = Committer {
                env: env.clone(),
                db: db.clone(),
                status: status.clone(),
                settled: settled.clone(),
                inbox,
                max_txns: options.max_group_txns.max(1),
                max_bytes: options.max_group_bytes,
                defer: options.defer,
                breaks,
                counts: counts.clone(),
            };
            tokio::spawn(committer.run());
        }
        Self {
            shared: Arc::new(Shared {
                env,
                limits: options.limits,
                writable,
                queue,
                db,
                status,
                settled,
                breaks,
                counts,
            }),
        }
    }

    /// What the committer and the reads were asked and did, and what the committer waits
    /// on: for a caller that wants to say why the store stopped answering. Reads memory
    /// only.
    pub fn activity(&self) -> Activity {
        let shared = &self.shared;
        shared
            .counts
            .activity(shared.settled.revision.load(Ordering::SeqCst))
    }

    /// Closes the store: answers the transactions submitted before, refuses every later
    /// call with [`MetaError::Closed`], and closes the file. Closing again does nothing.
    ///
    /// In a store that defers durability, the close makes durable every transaction held
    /// back, in its own commit, or fails.
    ///
    /// A poisoned store is closed without touching its file, as a crash would: it answers
    /// [`MetaError::Poisoned`] if it held back transactions, which are lost, and `Ok`
    /// otherwise.
    ///
    /// # Errors
    ///
    /// If the disk fails while closing the file, or the store was poisoned with
    /// transactions held back.
    pub async fn close(&self) -> Result<(), MetaError> {
        let shared = &self.shared;
        shared.status.closed.store(true, Ordering::SeqCst);
        let (ack, acked) = oneshot::channel();
        if shared.queue.send(Msg::Close(ack)).is_ok() {
            // An error says the committer is gone already.
            let _ = acked.await;
        }
        let Some(db) = shared.db.write().await.take() else {
            return Ok(());
        };
        let held = shared.status.held.load(Ordering::SeqCst);
        if shared.status.poisoned.load(Ordering::SeqCst) {
            drop(db);
            return if held {
                Err(MetaError::Poisoned)
            } else {
                Ok(())
            };
        }
        if held && shared.breaks.close_drops_held_back {
            // The deliberate bug: closed as a crash would, and said to be clean.
            drop(db);
            return Ok(());
        }
        // `redb`'s close commits what is held back, with the state of its allocator, in
        // two phases, then marks its header clean.
        let closed = shared.env.blocking(move || db.close()).await;
        if closed.is_ok() {
            shared.status.held.store(false, Ordering::SeqCst);
        }
        closed
    }

    /// Returns once every transaction answered before it is durable: in a store that defers
    /// durability, one commit of two phases holds every transaction held back, and those
    /// submitted with the barrier; with nothing held back, it commits nothing and syncs
    /// nothing. In a store that does not defer, and in one open for reading only, everything
    /// answered is durable already: it answers once the transactions submitted before it
    /// are answered.
    ///
    /// # Errors
    ///
    /// [`MetaError::Closed`] or [`MetaError::Poisoned`] if the store was closed or stopped,
    /// and any error of the disk, which poisons the store: what it held back may or may not
    /// be durable then, all of it or none, as the next open finds.
    pub async fn barrier(&self) -> Result<(), MetaError> {
        let shared = &self.shared;
        shared.status.check()?;
        if !shared.writable {
            return Ok(());
        }
        let (done, answered) = oneshot::channel();
        shared
            .queue
            .send(Msg::Barrier(done))
            .map_err(|_| MetaError::Closed)?;
        Counts::add(&shared.counts.barriers_asked, 1);
        // The committer dropped the answer only if it stopped first.
        let made = answered.await.unwrap_or(Err(MetaError::Closed));
        Counts::add(&shared.counts.barriers_answered, 1);
        made
    }

    /// Stops the store as an error of its disk would, for a caller that must never make
    /// durable what it holds back: every later call fails with [`MetaError::Poisoned`],
    /// nothing more is written to the file, and the close touches it no more. What a store
    /// that defers held back is lost: the next open finds the last barrier. A commit that
    /// already runs ends first.
    pub fn abandon(&self) {
        let shared = &self.shared;
        shared.status.poisoned.store(true, Ordering::SeqCst);
        shared.settled.stop();
    }

    /// Fails as every later call would once the store stopped: closed, or poisoned by an
    /// error of its disk or by [`LocalMeta::abandon`]. Reads memory only: for a caller that
    /// must know whether the store still works, as a group over it does, without a commit.
    ///
    /// # Errors
    ///
    /// [`MetaError::Closed`] or [`MetaError::Poisoned`].
    pub fn check_running(&self) -> Result<(), MetaError> {
        self.shared.status.check()
    }

    /// Validates `txn` and queues it for the committer.
    fn submit(&self, txn: Txn) -> Result<oneshot::Receiver<Result<Outcome, MetaError>>, MetaError> {
        let shared = &self.shared;
        txn.validate(&shared.limits)?;
        shared.status.check()?;
        if !shared.writable {
            return Err(MetaError::ReadOnly);
        }
        let (answer, answered) = oneshot::channel();
        shared
            .queue
            .send(Msg::Txn(txn, answer))
            .map_err(|_| MetaError::Closed)?;
        Counts::add(&shared.counts.txns_submitted, 1);
        Ok(answered)
    }

    /// Runs `work` in a read transaction, in blocking work, and answers once the revision
    /// it read is settled: known durable, or in a store that defers, known applied.
    ///
    /// `redb` makes a commit visible once its syncs have returned. But in the simulation,
    /// other tasks see a blocking work all at once, before the disk time it sleeps has passed:
    /// a read can see a commit that a power cut then undoes. So a read that saw a revision
    /// not yet known durable waits for the committer to know it, and no read ever answers
    /// with a state a power cut could still undo. On a real disk the wait is short: the
    /// committer knows as soon as its blocking work returns. In a store that defers, a read
    /// waits only for the commit that it saw to return: what it shows is held back, as the
    /// answers of the transactions are.
    async fn read<T, F>(&self, work: F) -> Result<Read<T>, MetaError>
    where
        T: Send + 'static,
        F: FnOnce(&ReadTransaction) -> Result<Read<T>, MetaError> + Send + 'static,
    {
        let counts = &self.shared.counts;
        Counts::add(&counts.reads_started, 1);
        let read = self.read_settled(work).await;
        Counts::add(&counts.reads_answered, 1);
        read
    }

    /// [`LocalMeta::read`], uncounted.
    async fn read_settled<T, F>(&self, work: F) -> Result<Read<T>, MetaError>
    where
        T: Send + 'static,
        F: FnOnce(&ReadTransaction) -> Result<Read<T>, MetaError> + Send + 'static,
    {
        let shared = &self.shared;
        shared.status.check()?;
        let db = shared.db.clone().read_owned().await;
        let status = shared.status.clone();
        let result = shared
            .env
            .blocking(move || {
                let db = db.as_ref().ok_or(MetaError::Closed)?;
                status.check()?;
                let read = db.database.begin_read().map_err(engine)?;
                work(&read)
            })
            .await;
        if let Err(error) = &result {
            shared.status.note(error);
        }
        let read = result?;
        let settled = shared.settled.reach(read.revision).await;
        // A read that ends after the store was poisoned is refused: it may have seen a
        // commit that failed.
        shared.status.check()?;
        if !settled {
            return Err(MetaError::Closed);
        }
        Ok(read)
    }

    /// [`MetaBackend::txn`] with the deliberate bug that checks conditions outside the
    /// commit: in a read of their own, after which the commit applies the writes without
    /// checking again.
    async fn txn_checked_outside(&self, txn: Txn) -> Result<Outcome, MetaError> {
        txn.validate(&self.shared.limits)?;
        let Txn { conditions, writes } = txn;
        let conditions = Txn::new(conditions, Vec::new());
        let failed = self
            .read(move |read| {
                let view = ReadView {
                    entries: read.open_table(ENTRIES).map_err(engine)?,
                    revision: revision(&read.open_table(STATE).map_err(engine)?)?,
                };
                Ok(Read {
                    revision: view.revision,
                    value: machine::failed_conditions(&view, &conditions)?,
                })
            })
            .await?
            .value;
        if !failed.is_empty() {
            return Ok(Outcome::Conflict { failed });
        }
        match self.submit(Txn::new(Vec::new(), writes)) {
            Ok(answered) => answered.await.unwrap_or(Err(MetaError::Closed)),
            Err(error) => Err(error),
        }
    }
}

impl<E: Env> fmt::Debug for LocalMeta<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalMeta")
            .field("status", &self.shared.status)
            .finish_non_exhaustive()
    }
}

impl<E: Env> MetaBackend for LocalMeta<E> {
    /// Queues `txn` when called, and answers once the commit that applies it is durable; in
    /// a store that defers durability, once it is applied.
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        let submitted = if self.shared.breaks.conditions_outside_commit {
            Err((self.clone(), txn))
        } else {
            Ok(self.submit(txn))
        };
        async move {
            match submitted {
                // The committer dropped the answer only if it stopped first.
                Ok(Ok(answered)) => answered.await.unwrap_or(Err(MetaError::Closed)),
                Ok(Err(error)) => Err(error),
                Err((store, txn)) => store.txn_checked_outside(txn).await,
            }
        }
    }

    async fn get(&self, key: &[u8]) -> Result<Read<Option<Entry>>, MetaError> {
        let key = key.to_vec();
        self.read(move |read| read_entry(read, &key)).await
    }

    /// Every key in one read transaction, in one blocking work.
    async fn get_many(&self, keys: Vec<Key>) -> Result<Read<Vec<Option<Entry>>>, MetaError> {
        self.read(move |read| read_entries(read, &keys)).await
    }

    async fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> Result<Read<Vec<(Key, Entry)>>, MetaError> {
        self.read(move |read| read_range(read, &range, limit)).await
    }
}

/// The task that applies every transaction, in groups.
struct Committer<E> {
    env: E,
    db: Arc<RwLock<Option<Db>>>,
    status: Arc<Status>,
    settled: Arc<Settled>,
    inbox: mpsc::UnboundedReceiver<Msg>,
    max_txns: usize,
    max_bytes: usize,
    /// Whether the store defers durability to a barrier.
    defer: bool,
    breaks: Breaks,
    /// What it tells of what it does.
    counts: Arc<Counts>,
}

/// What the committer takes from its queue for one round.
#[derive(Default)]
struct Taken {
    group: Vec<Pending>,
    barriers: Vec<Done>,
    pictures: Vec<PictureAnswer>,
    installs: Vec<Install>,
    closing: Vec<oneshot::Sender<()>>,
}

/// How a group is committed.
#[derive(Clone, Copy, Debug)]
struct Commit {
    /// With immediate durability; else held back.
    durable: bool,
    /// Even if the group changes nothing: to make durable what is held back.
    always: bool,
    /// Rolled back once answered: the deliberate bug that answers what it does not apply.
    roll_back: bool,
}

impl<E: Env> Committer<E> {
    async fn run(mut self) {
        self.serve().await;
        self.counts.committer(CommitterDoing::Stopped);
    }

    async fn serve(&mut self) {
        // The queue ends when every clone of the store is dropped.
        loop {
            self.counts.committer(CommitterDoing::Idle);
            let Some(first) = self.inbox.recv().await else {
                break;
            };
            let Taken {
                group,
                mut barriers,
                pictures,
                installs,
                mut closing,
            } = self.take(first);
            // A picture is taken after a durable commit: a barrier's.
            let pictured = if pictures.is_empty() {
                None
            } else {
                let (done, made) = oneshot::channel();
                barriers.push(done);
                Some(made)
            };
            self.commit(group, barriers).await;
            if let Some(made) = pictured {
                self.picture(pictures, made).await;
            }
            for install in installs {
                self.install(install).await;
            }
            if !closing.is_empty() {
                self.inbox.close();
                while let Ok(msg) = self.inbox.try_recv() {
                    msg.refuse(&mut closing);
                }
                self.settled.stop();
                for ack in closing {
                    let _ = ack.send(());
                }
                return;
            }
        }
        self.settled.stop();
    }

    /// Takes `first` and what waits after it, up to the end of a group: a barrier, a
    /// picture, an install or a close ends it, as do the limits of a group.
    fn take(&mut self, first: Msg) -> Taken {
        let mut taken = Taken::default();
        let mut bytes = 0_usize;
        let mut next = Some(first);
        while let Some(msg) = next.take() {
            match msg {
                Msg::Txn(txn, answer) => taken.group.push(Pending::Txn(txn, answer)),
                Msg::Logged(logged, answer) => taken.group.push(Pending::Logged(logged, answer)),
                Msg::Barrier(done) => taken.barriers.push(done),
                Msg::Picture(answer) => taken.pictures.push(answer),
                Msg::Install(install) => taken.installs.push(*install),
                Msg::Close(ack) => taken.closing.push(ack),
            }
            bytes = bytes.saturating_add(taken.group.last().map_or(0, Pending::size));
            // A barrier ends its group: the transactions after it may wait for the next.
            let open = taken.closing.is_empty()
                && taken.barriers.is_empty()
                && taken.pictures.is_empty()
                && taken.installs.is_empty();
            if open && taken.group.len() < self.max_txns && bytes < self.max_bytes {
                next = self.inbox.try_recv().ok();
            }
        }
        taken
    }

    /// Applies `group` in one commit, and answers each transaction once it is durable, or in
    /// a store that defers, once it is applied; then answers `barriers`. With a barrier, in a
    /// store that defers, the commit is durable, and made even with no transaction if any is
    /// held back.
    async fn commit(&self, group: Vec<Pending>, barriers: Vec<Done>) {
        let txns = group.len() as u64;
        self.apply(group, barriers).await;
        Counts::add(&self.counts.txns_answered, txns);
        Counts::add(&self.counts.groups, 1);
    }

    /// [`Committer::commit`], uncounted.
    async fn apply(&self, group: Vec<Pending>, mut barriers: Vec<Done>) {
        let held = self.status.held.load(Ordering::SeqCst);
        let durable = !self.defer || !barriers.is_empty() || self.breaks.durable_mid_session;
        let how = Commit {
            durable,
            always: self.defer && durable && held,
            roll_back: self.defer && !durable && self.breaks.held_back_rolled_back,
        };
        if group.is_empty() && !how.always {
            // Nothing to commit: what was answered is durable already, or the store stopped.
            let status = self.status.check();
            for done in barriers {
                let _ = done.send(status.clone());
            }
            return;
        }
        let (works, mut replies): (Vec<Work>, Vec<Reply>) =
            group.into_iter().map(Pending::split).unzip();
        // Answered before the commit, with the deliberate bugs that do so.
        let early = if self.breaks.answer_before_durable {
            std::mem::take(&mut replies)
        } else {
            Vec::new()
        };
        let early_barriers = if self.breaks.barrier_before_durable {
            std::mem::take(&mut barriers)
        } else {
            Vec::new()
        };
        let applied = if let Err(error) = self.status.check() {
            Err(error)
        } else {
            self.counts.committer(CommitterDoing::Database);
            let db = self.db.clone().read_owned().await;
            self.counts.committer(CommitterDoing::Applying);
            self.env
                .blocking(move || {
                    let db = db.as_ref().ok_or(MetaError::Closed)?;
                    apply_group(db.database.writer()?, &works, how, |answers| {
                        for (reply, answered) in early.into_iter().zip(answers) {
                            reply.send(Ok(answered.clone()));
                        }
                        for done in early_barriers {
                            let _ = done.send(Ok(()));
                        }
                    })
                })
                .await
        };
        let (answers, made) = match applied {
            Ok((answers, Ok(made))) => (answers, made),
            // The deliberate bug that answers a group whose commit failed as if it were
            // stored.
            Ok((answers, Err(error))) if self.breaks.answer_failed_group => {
                self.fail(&error);
                for (reply, answered) in replies.into_iter().zip(answers) {
                    reply.send(Ok(answered));
                }
                for done in barriers {
                    let _ = done.send(Err(error.clone()));
                }
                return;
            }
            Ok((_, Err(error))) | Err(error) => {
                self.fail(&error);
                for reply in replies {
                    reply.send(Err(error.clone()));
                }
                for done in barriers {
                    let _ = done.send(Err(error.clone()));
                }
                return;
            }
        };
        if made && durable {
            self.status.held.store(false, Ordering::SeqCst);
        } else if made {
            self.status.held.store(true, Ordering::SeqCst);
        }
        if let Some(last) = answers.iter().flat_map(Answered::revisions).max() {
            self.settled.advance(last);
        }
        for (reply, answered) in replies.into_iter().zip(answers) {
            reply.send(Ok(answered));
        }
        for done in barriers {
            let _ = done.send(Ok(()));
        }
    }

    /// Notes the error of a commit: one of the disk poisons the store, and stops the reads
    /// that wait for a later revision to settle.
    fn fail(&self, error: &MetaError) {
        self.status.note(error);
        if self.status.check().is_err() {
            self.settled.stop();
        }
    }
}

/// The view of the rules over the tables of a write transaction.
struct Group<'t> {
    entries: redb::Table<'t, &'static [u8], &'static [u8]>,
    state: redb::Table<'t, &'static str, u64>,
    revision: u64,
}

impl View for Group<'_> {
    fn revision(&self) -> Result<u64, MetaError> {
        Ok(self.revision)
    }

    fn version(&self, key: &[u8]) -> Result<Option<u64>, MetaError> {
        version(&self.entries, key)
    }
}

impl Table for Group<'_> {
    fn put(&mut self, key: &[u8], value: &[u8], version: u64) -> Result<(), MetaError> {
        let mut stored = Vec::with_capacity(VERSION_LEN + value.len());
        stored.extend_from_slice(&version.to_be_bytes());
        stored.extend_from_slice(value);
        self.entries
            .insert(key, stored.as_slice())
            .map_err(engine)?;
        Ok(())
    }

    fn delete(&mut self, key: &[u8]) -> Result<(), MetaError> {
        self.entries.remove(key).map_err(engine)?;
        Ok(())
    }

    fn set_revision(&mut self, revision: u64) -> Result<(), MetaError> {
        self.state.insert(REVISION_KEY, revision).map_err(engine)?;
        self.revision = revision;
        Ok(())
    }
}

/// The view of the rules over the tables of a read transaction.
struct ReadView {
    entries: ReadOnlyTable<&'static [u8], &'static [u8]>,
    revision: u64,
}

impl View for ReadView {
    fn revision(&self) -> Result<u64, MetaError> {
        Ok(self.revision)
    }

    fn version(&self, key: &[u8]) -> Result<Option<u64>, MetaError> {
        version(&self.entries, key)
    }
}

/// The version of `key` in the entries.
fn version(
    entries: &impl ReadableTable<&'static [u8], &'static [u8]>,
    key: &[u8],
) -> Result<Option<u64>, MetaError> {
    match entries.get(key).map_err(engine)? {
        Some(stored) => Ok(Some(decode(stored.value())?.version)),
        None => Ok(None),
    }
}

/// Applies `works` in order, in one write transaction committed as `how` says: with
/// immediate durability, or held back. A batch of a log's entries writes the group's record
/// in the same transaction as its writes. Calls `before_commit` with the answer of each,
/// then commits; returns the answers and how the commit went: whether it made a commit. An
/// error before the commit stores nothing of the group; a commit that failed may have
/// stored all of it, or nothing.
///
/// A durable commit is in two phases (see [`begin_write`]): two syncs, which the
/// transactions of a group share, and which make durable every commit held back before it.
/// A commit held back syncs nothing. A group that changes nothing is not committed, unless
/// `how` says to make durable what is held back.
fn apply_group(
    db: &Database,
    works: &[Work],
    how: Commit,
    before_commit: impl FnOnce(&[Answered]),
) -> Result<(Vec<Answered>, Result<bool, MetaError>), MetaError> {
    let mut write = begin_write(db)?;
    if !how.durable {
        write.set_durability(Durability::None).map_err(engine)?;
    }
    let mut answers = Vec::with_capacity(works.len());
    let changed = {
        let state = write.open_table(STATE).map_err(engine)?;
        let start = revision(&state)?;
        let mut group = Group {
            entries: write.open_table(ENTRIES).map_err(engine)?,
            state,
            revision: start,
        };
        let mut record = None;
        for work in works {
            answers.push(match work {
                Work::Txn(txn) => Answered::Txn(apply_one(&mut group, txn)?),
                Work::Logged(logged) => {
                    record = Some(&logged.state);
                    Answered::Logged(group::apply_entries(&mut group, &logged.txns)?)
                }
            });
        }
        if let Some(record) = record {
            group::write_state(&write, record)?;
        }
        group.revision != start || record.is_some()
    };
    before_commit(&answers);
    let committed = if (changed && !how.roll_back) || how.always {
        write.commit().map(|()| true).map_err(engine)
    } else {
        write.abort().map(|()| false).map_err(engine)
    };
    Ok((answers, committed))
}

/// Applies the valid transaction `txn` to `group`: its outcome, or why it is invalid, found
/// before any write; or the error of the store, which stops the group.
fn apply_one(group: &mut Group<'_>, txn: &Txn) -> Result<Result<Outcome, MetaError>, MetaError> {
    match machine::apply(group, txn) {
        Ok(outcome) => Ok(Ok(outcome)),
        // Found before any write: the transaction changed nothing.
        Err(error @ (MetaError::Invalid(_) | MetaError::RevisionExhausted)) => Ok(Err(error)),
        Err(error) => Err(error),
    }
}

/// A write transaction that commits in two phases, with immediate durability.
///
/// In one phase, `redb` would write the pages and the header of a commit, and sync them
/// together; after a power cut, it would tell a whole commit from a torn one by checksums
/// that are not cryptographic. The values are chosen by users: one who could also order the
/// writes to the disk and cut its power might forge a torn commit whose checksums match, as
/// `redb`'s documentation describes. In two phases, the commit is synced before the header
/// points to it, and synced again once it does: no checksum decides.
fn begin_write(db: &Database) -> Result<WriteTransaction, MetaError> {
    let mut write = db.begin_write().map_err(engine)?;
    write.set_two_phase_commit(true);
    Ok(write)
}

/// The length of the version before each stored value.
const VERSION_LEN: usize = 8;

fn decode(stored: &[u8]) -> Result<Entry, MetaError> {
    let (version, value) = stored
        .split_first_chunk::<VERSION_LEN>()
        .ok_or_else(|| MetaError::Corrupt("an entry is shorter than its version".to_owned()))?;
    Ok(Entry {
        value: value.to_vec(),
        version: u64::from_be_bytes(*version),
    })
}

fn revision(state: &impl ReadableTable<&'static str, u64>) -> Result<u64, MetaError> {
    state
        .get(REVISION_KEY)
        .map_err(engine)?
        .map(|stored| stored.value())
        .ok_or_else(|| MetaError::Corrupt("the revision is missing".to_owned()))
}

fn read_entry(read: &ReadTransaction, key: &[u8]) -> Result<Read<Option<Entry>>, MetaError> {
    let state = read.open_table(STATE).map_err(engine)?;
    let entries = read.open_table(ENTRIES).map_err(engine)?;
    let value = match entries.get(key).map_err(engine)? {
        Some(stored) => Some(decode(stored.value())?),
        None => None,
    };
    Ok(Read {
        revision: revision(&state)?,
        value,
    })
}

fn read_entries(
    read: &ReadTransaction,
    keys: &[Key],
) -> Result<Read<Vec<Option<Entry>>>, MetaError> {
    let state = read.open_table(STATE).map_err(engine)?;
    let entries = read.open_table(ENTRIES).map_err(engine)?;
    let mut value = Vec::with_capacity(keys.len());
    for key in keys {
        value.push(match entries.get(key.as_slice()).map_err(engine)? {
            Some(stored) => Some(decode(stored.value())?),
            None => None,
        });
    }
    Ok(Read {
        revision: revision(&state)?,
        value,
    })
}

fn read_range(
    read: &ReadTransaction,
    range: &KeyRange,
    limit: usize,
) -> Result<Read<Vec<(Key, Entry)>>, MetaError> {
    let state = read.open_table(STATE).map_err(engine)?;
    let entries = read.open_table(ENTRIES).map_err(engine)?;
    let mut found = Vec::new();
    if limit > 0 && !range.is_empty() {
        let bounds = (
            range.start.as_ref().map(Vec::as_slice),
            range.end.as_ref().map(Vec::as_slice),
        );
        for item in entries.range(bounds).map_err(engine)? {
            let (key, stored) = item.map_err(engine)?;
            found.push((key.value().to_vec(), decode(stored.value())?));
            if found.len() == limit {
                break;
            }
        }
    }
    Ok(Read {
        revision: revision(&state)?,
        value: found,
    })
}

/// Makes a new, empty store under another name in `dir` if `dir` has no store, making `dir`
/// too if it is missing, and says whether it did. The entries of `dir` and of the directories
/// made for it are durable first (see [`LocalMeta::open`]); the new store is synced, and
/// closed.
fn make_if_missing<F: Fs>(fs: &F, dir: &Path, cache_bytes: usize) -> Result<bool, MetaError> {
    let made = missing(fs, dir)?;
    fs.create_dir_all(dir).map_err(disk)?;
    match fs.open(&dir.join(LOCAL_FILE), &OpenOptions::read_write()) {
        Ok(_) => return Ok(false),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(disk(error)),
        Err(_) => {}
    }
    // The entry of the store's own directory, whoever made it, and those of the directories
    // made here.
    let entries = made
        .iter()
        .map(PathBuf::as_path)
        .filter(|made| *made != dir);
    for entry in std::iter::once(dir).chain(entries) {
        if let Some(parent) = entry
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs.sync_dir(parent).map_err(disk)?;
        }
    }
    let fresh = dir.join(NEW_FILE);
    // What a crash left of an earlier attempt.
    match fs.remove_file(&fresh) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(disk(error)),
        _ => {}
    }
    let file = fs.open(&fresh, &OpenOptions::create_new()).map_err(disk)?;
    let db = Db::start(file, cache_bytes)?;
    let write = begin_write(db.database.writer()?)?;
    {
        let _entries = write.open_table(ENTRIES).map_err(engine)?;
        let mut state = write.open_table(STATE).map_err(engine)?;
        state.insert(FORMAT_KEY, FORMAT).map_err(engine)?;
        state.insert(REVISION_KEY, 0).map_err(engine)?;
    }
    write.commit().map_err(engine)?;
    db.close()?;
    Ok(true)
}

/// `dir` and the directories above it that are missing, up to the first that exists.
fn missing<F: Fs>(fs: &F, dir: &Path) -> Result<Vec<PathBuf>, MetaError> {
    let mut missing = Vec::new();
    for at in dir.ancestors().filter(|at| !at.as_os_str().is_empty()) {
        match fs.metadata(at) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(at.to_path_buf());
            }
            Err(error) => return Err(disk(error)),
        }
    }
    Ok(missing)
}

/// Renames the new store of `dir` into place, durably.
fn put_in_place<F: Fs>(fs: &F, dir: &Path) -> Result<(), MetaError> {
    fs.rename(&dir.join(NEW_FILE), &dir.join(LOCAL_FILE))
        .map_err(disk)?;
    fs.sync_dir(dir).map_err(disk)?;
    Ok(())
}

/// Opens the store in the file `path` for writing, and says its state.
fn open_db<F: Fs>(fs: &F, path: &Path, cache_bytes: usize) -> Result<(Db, State), MetaError> {
    let file = fs.open(path, &OpenOptions::read_write()).map_err(disk)?;
    let db = Db::start(file, cache_bytes)?;
    let state = check_format(&db.database)?;
    Ok((db, state))
}

/// What an opening reads of the state of a store.
struct State {
    revision: u64,
    /// Whether the store's name is durable: see the module documentation.
    placed: bool,
}

/// Checks that the database is a store of this format, and returns its state, read in the
/// same read transaction.
fn check_format(db: &Handle) -> Result<State, MetaError> {
    let read = db.begin_read().map_err(engine)?;
    let state = read.open_table(STATE).map_err(engine)?;
    let format = state
        .get(FORMAT_KEY)
        .map_err(engine)?
        .map(|stored| stored.value());
    if format != Some(FORMAT) {
        return Err(MetaError::Corrupt(format!(
            "the file is in format {format:?}, not {FORMAT}"
        )));
    }
    read.open_table(ENTRIES).map_err(engine)?;
    Ok(State {
        revision: revision(&state)?,
        placed: state.get(PLACED_KEY).map_err(engine)?.is_some(),
    })
}

/// Records that the store's name is durable, in a durable transaction of its own: called
/// once the sync of the store's directory after the rename has returned.
fn place(db: &Database) -> Result<(), MetaError> {
    let write = begin_write(db)?;
    write
        .open_table(STATE)
        .map_err(engine)?
        .insert(PLACED_KEY, 1)
        .map_err(engine)?;
    write.commit().map_err(engine)
}

fn disk(error: io::Error) -> MetaError {
    MetaError::Io(Arc::new(error))
}

/// The error of the store for an error of `redb`.
fn engine(error: impl Into<redb::Error>) -> MetaError {
    match error.into() {
        // How `redb` says that a file isn't one of its databases.
        redb::Error::Io(error) if error.kind() == io::ErrorKind::InvalidData => {
            MetaError::Corrupt(error.to_string())
        }
        redb::Error::Io(error) => disk(error),
        redb::Error::PreviousIo => MetaError::Poisoned,
        redb::Error::Corrupted(why) => MetaError::Corrupt(why),
        error @ (redb::Error::UpgradeRequired(_)
        | redb::Error::TableDoesNotExist(_)
        | redb::Error::TableTypeMismatch(_)
        | redb::Error::TableIsMultimap(_)
        | redb::Error::TypeDefinitionChanged(_)) => MetaError::Corrupt(error.to_string()),
        error => MetaError::Internal(error.to_string()),
    }
}
