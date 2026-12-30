//! A toy service for the trial: a replicated append-only log of `u64` values, on a fixed
//! primary and two backups, written against `urd_env::Env` only.
//!
//! - A client sends `Append(value)` to the primary. The primary appends the record to its
//!   log file and syncs it; replicators push it to the backups, which append, sync and
//!   answer with their length. The primary answers the client once it and at least one
//!   backup hold the record durably. A value already in the log is not appended again, so
//!   the client can retry.
//! - Records have a fixed size, so a host that boots tells a torn tail (fewer bytes than a
//!   record, at the end) from damage (a whole record that doesn't decode). It cuts the log
//!   there and syncs. A backup then catches up from the primary. A primary that found
//!   damage asks both backups for what follows, and takes the longest answer: every
//!   acknowledged record is durable on one of them.
//! - Any disk error stops the process (fail-stop): after a failed sync, nobody knows what
//!   the disk holds. The next boot finds out.
//!
//! [`Bug`] breaks it on purpose, and [`Plant`] plants non-determinism, for the tests that
//! check that the simulation catches both.

#![allow(dead_code, reason = "each test crate uses a part of the toy")]
#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

#[cfg(feature = "sim")]
pub(crate) mod sim;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use urd_env::{Env, File, FileOf, Fs, Listener, Net, OpenOptions, StreamOf};
use urd_types::frame::{self, Codec, Frame, HEADER_LEN, TRAILER_LEN};
use urd_types::hash::Hash;

/// The port every host listens on, in the simulation.
pub(crate) const PORT: u16 = 7000;
pub(crate) const PRIMARY: &str = "primary";
pub(crate) const BACKUPS: [&str; 2] = ["backup1", "backup2"];

/// The bytes of a value's record that are not the value: they make records big enough
/// to cross sector boundaries, where a crash tears them.
const PAYLOAD_LEN: usize = 200;
/// The size of a record on disk.
pub(crate) const RECORD_LEN: usize = HEADER_LEN + PAYLOAD_LEN + TRAILER_LEN;

/// How long a call may take before it is given up, and a stalled stream with it.
const CALL_TIMEOUT: Duration = Duration::from_millis(300);
/// How long to wait before trying again.
const RETRY: Duration = Duration::from_millis(20);
/// How often a replicator asks an idle backup how far it is.
const HEARTBEAT: Duration = Duration::from_millis(100);
/// The most records one replication call carries.
const BATCH: usize = 64;
/// The largest message, in bytes.
const MAX_MESSAGE: usize = 1 << 20;

/// A bug to switch on, to check that the trial catches it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bug {
    None,
    /// The primary answers the client before its own sync.
    PrimaryAnswersBeforeSync,
    /// A backup acknowledges a record before its sync.
    BackupAcksBeforeSync,
    /// Recovery doesn't cut the log at a torn or damaged record.
    RecoveryKeepsTornTail,
}

/// A source of non-determinism to plant, to check that the determinism tests see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Plant {
    None,
    /// The client's pause between appends comes from the operating system's randomness.
    OsRandom,
    /// The client's pause between appends comes from the real clock.
    RealClock,
    /// The primary wakes its replicators in the order of a `HashMap`.
    HashOrder,
    /// The client's pause between appends depends on a hash seed drawn once per process:
    /// the same in every run of a process, different in another process.
    ProcessSeed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Primary,
    Backup,
}

/// Where everything is.
#[derive(Clone, Debug)]
pub(crate) struct Config {
    pub(crate) bug: Bug,
    pub(crate) plant: Plant,
    /// The directory of this host's log.
    pub(crate) dir: PathBuf,
    pub(crate) primary: (String, u16),
    pub(crate) backups: [(String, u16); 2],
}

impl Config {
    /// The configuration inside the simulation: hosts by name, all on [`PORT`].
    pub(crate) fn simulated(bug: Bug, plant: Plant) -> Self {
        Self {
            bug,
            plant,
            dir: PathBuf::from("/data"),
            primary: (PRIMARY.to_owned(), PORT),
            backups: BACKUPS.map(|name| (name.to_owned(), PORT)),
        }
    }
}

/// The path of the log in `dir`.
pub(crate) fn log_path(dir: &Path) -> PathBuf {
    dir.join("log")
}

// ----- records -----

/// The record of `value`.
pub(crate) fn encode_record(value: u64) -> Vec<u8> {
    let bytes = value.to_le_bytes();
    let mut payload = [0; PAYLOAD_LEN];
    for chunk in payload.chunks_mut(bytes.len()) {
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    let mut id = [0; Hash::LEN];
    id[..bytes.len()].copy_from_slice(&bytes);
    let record = Frame {
        id: Hash::from_bytes(id),
        tag: 0,
        codec: Codec::None,
        raw_len: u32::try_from(PAYLOAD_LEN).unwrap(),
        payload: &payload,
    };
    let mut out = Vec::with_capacity(RECORD_LEN);
    frame::encode(&record, &mut out).unwrap();
    out
}

/// What ends a log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tail {
    /// The last record is whole.
    Clean,
    /// Fewer bytes than a record, at this offset: a write a crash cut short.
    Torn(u64),
    /// A whole record that doesn't decode, at this offset.
    Damaged(u64),
}

/// The values of a log, up to the first record that is torn or damaged.
pub(crate) fn scan(bytes: &[u8]) -> (Vec<u64>, Tail) {
    let mut values = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let rest = &bytes[at..];
        let offset = at as u64;
        match frame::decode(rest) {
            Ok((record, len)) if len == RECORD_LEN => {
                let mut value = [0; 8];
                value.copy_from_slice(&record.payload[..8]);
                values.push(u64::from_le_bytes(value));
                at += len;
            }
            _ if rest.len() < RECORD_LEN => return (values, Tail::Torn(offset)),
            _ => return (values, Tail::Damaged(offset)),
        }
    }
    (values, Tail::Clean)
}

// ----- messages -----

#[derive(Clone, Debug, PartialEq, Eq)]
enum Request {
    Append(u64),
    Replicate { start: u64, values: Vec<u64> },
    Fetch { from: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Response {
    Appended,
    Length(u64),
    Values(Vec<u64>),
    Busy,
}

fn malformed() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "malformed message")
}

fn put_values(out: &mut Vec<u8>, values: &[u64]) {
    out.extend_from_slice(&u32::try_from(values.len()).unwrap().to_le_bytes());
    for value in values {
        out.extend_from_slice(&value.to_le_bytes());
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let (head, rest) = self.0.split_first_chunk::<N>().ok_or_else(malformed)?;
        self.0 = rest;
        Ok(*head)
    }

    fn u64(&mut self) -> io::Result<u64> {
        self.take().map(u64::from_le_bytes)
    }

    fn values(&mut self) -> io::Result<Vec<u64>> {
        let count = u32::from_le_bytes(self.take()?);
        (0..count).map(|_| self.u64()).collect()
    }

    fn end<T>(&self, value: T) -> io::Result<T> {
        if self.0.is_empty() {
            Ok(value)
        } else {
            Err(malformed())
        }
    }
}

impl Request {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Self::Append(value) => {
                out.push(1);
                out.extend_from_slice(&value.to_le_bytes());
            }
            Self::Replicate { start, values } => {
                out.push(2);
                out.extend_from_slice(&start.to_le_bytes());
                put_values(&mut out, values);
            }
            Self::Fetch { from } => {
                out.push(3);
                out.extend_from_slice(&from.to_le_bytes());
            }
        }
        out
    }

    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut reader = Reader(bytes);
        let request = match reader.take::<1>()? {
            [1] => Self::Append(reader.u64()?),
            [2] => Self::Replicate {
                start: reader.u64()?,
                values: reader.values()?,
            },
            [3] => Self::Fetch {
                from: reader.u64()?,
            },
            _ => return Err(malformed()),
        };
        reader.end(request)
    }
}

impl Response {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Self::Appended => out.push(1),
            Self::Length(len) => {
                out.push(2);
                out.extend_from_slice(&len.to_le_bytes());
            }
            Self::Values(values) => {
                out.push(3);
                put_values(&mut out, values);
            }
            Self::Busy => out.push(4),
        }
        out
    }

    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut reader = Reader(bytes);
        let response = match reader.take::<1>()? {
            [1] => Self::Appended,
            [2] => Self::Length(reader.u64()?),
            [3] => Self::Values(reader.values()?),
            [4] => Self::Busy,
            _ => return Err(malformed()),
        };
        reader.end(response)
    }
}

async fn send(stream: &mut (impl AsyncWrite + Unpin), body: &[u8]) -> io::Result<()> {
    let len = u32::try_from(body.len()).map_err(|_| malformed())?;
    let mut message = len.to_le_bytes().to_vec();
    message.extend_from_slice(body);
    stream.write_all(&message).await?;
    stream.flush().await
}

async fn receive(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let mut len = [0; 4];
    stream.read_exact(&mut len).await?;
    let len = usize::try_from(u32::from_le_bytes(len)).map_err(|_| malformed())?;
    if len > MAX_MESSAGE {
        return Err(malformed());
    }
    let mut body = vec![0; len];
    stream.read_exact(&mut body).await?;
    Ok(body)
}

fn timed_out() -> io::Error {
    io::Error::from(io::ErrorKind::TimedOut)
}

/// Sends `request` to `to` on a new connection, and waits for the answer.
async fn call<E: Env>(env: &E, to: &(String, u16), request: &Request) -> io::Result<Response> {
    let exchange = async {
        let mut stream = env.net().connect(&to.0, to.1).await?;
        send(&mut stream, &request.encode()).await?;
        Response::decode(&receive(&mut stream).await?)
    };
    tokio::time::timeout(CALL_TIMEOUT, exchange)
        .await
        .map_err(|_| timed_out())?
}

// ----- the log file -----

/// The log file, through `env.blocking`: each operation is its own blocking call, so that a
/// crash can fall between a write and its sync.
struct LogFile<E: Env> {
    env: E,
    file: Arc<FileOf<E>>,
}

impl<E: Env> LogFile<E> {
    async fn open(env: &E, dir: &Path) -> io::Result<Self> {
        let fs = env.fs().clone();
        let dir = dir.to_owned();
        let file = env
            .blocking(move || {
                fs.create_dir_all(&dir)?;
                if let Some(parent) = dir.parent() {
                    fs.sync_dir(parent)?;
                }
                let file = fs.open(&log_path(&dir), &OpenOptions::create())?;
                fs.sync_dir(&dir)?;
                Ok::<_, io::Error>(file)
            })
            .await?;
        Ok(Self {
            env: env.clone(),
            file: Arc::new(file),
        })
    }

    async fn run<T: Send + 'static>(
        &self,
        op: impl FnOnce(&FileOf<E>) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let file = self.file.clone();
        self.env.blocking(move || op(&file)).await
    }

    async fn read_all(&self) -> io::Result<Vec<u8>> {
        self.run(|file| {
            let len = usize::try_from(file.len()?).map_err(|_| malformed())?;
            let mut bytes = vec![0; len];
            file.read_exact_at(&mut bytes, 0)?;
            Ok(bytes)
        })
        .await
    }

    /// Appends at the end of the file.
    async fn append(&self, values: &[u64]) -> io::Result<()> {
        let bytes: Vec<u8> = values.iter().flat_map(|&v| encode_record(v)).collect();
        self.run(move |file| file.write_all_at(&bytes, file.len()?))
            .await
    }

    async fn write_at(&self, offset: u64, values: &[u64]) -> io::Result<()> {
        let bytes: Vec<u8> = values.iter().flat_map(|&v| encode_record(v)).collect();
        self.run(move |file| file.write_all_at(&bytes, offset))
            .await
    }

    async fn cut(&self, len: u64) -> io::Result<()> {
        self.run(move |file| file.set_len(len)).await
    }

    async fn sync(&self) -> io::Result<()> {
        self.run(File::sync_data).await
    }
}

// ----- a host -----

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Node<E: Env> {
    env: E,
    config: Config,
    role: Role,
    log: LogFile<E>,
    /// The values in the log, as far as it is durable (but see the bugs).
    values: Mutex<Vec<u64>>,
    /// Held while the log changes.
    writing: tokio::sync::Mutex<()>,
    /// The primary's knowledge of each backup's durable length.
    acked: Mutex<[u64; 2]>,
    /// Wakes each replicator: the log grew.
    kick: [Notify; 2],
    /// Wakes the clients waiting for a backup: a backup's length grew.
    progress: Notify,
    /// The disk error that stops the process.
    failure: Mutex<Option<io::Error>>,
    failed: Notify,
}

/// Runs a host: binds [`PORT`]'s port of the role, then serves.
pub(crate) async fn run<E: Env>(env: E, config: Config, role: Role) -> io::Result<()> {
    let listener = env.net().bind(PORT).await?;
    serve(env, config, role, listener).await
}

/// Recovers the log, then serves on `listener` until a disk error stops the process.
pub(crate) async fn serve<E: Env>(
    env: E,
    config: Config,
    role: Role,
    listener: <E::Net as Net>::Listener,
) -> io::Result<()> {
    let log = LogFile::open(&env, &config.dir).await?;
    let (mut values, tail) = scan(&log.read_all().await?);
    let keeps_tail = config.bug == Bug::RecoveryKeepsTornTail;
    match tail {
        Tail::Clean => {}
        Tail::Damaged(at) if role == Role::Primary => {
            // Acknowledged records may follow the damage: get them back from the backups
            // before touching the log, then write them over the damage, and only then cut
            // what is left. Stopped at any point, the next boot still sees the damage, or
            // holds the records.
            let missing = fetch_longest(&env, &config, values.len() as u64).await;
            if keeps_tail {
                log.append(&missing).await?;
            } else {
                log.write_at(at, &missing).await?;
                log.cut(at + (missing.len() * RECORD_LEN) as u64).await?;
            }
            values.extend(missing);
        }
        Tail::Torn(at) | Tail::Damaged(at) => {
            if !keeps_tail {
                log.cut(at).await?;
            }
        }
    }
    // After a process restart, the log may hold writes that were never synced.
    log.sync().await?;

    let node = Arc::new(Node {
        env,
        config,
        role,
        log,
        values: Mutex::new(values),
        writing: tokio::sync::Mutex::new(()),
        acked: Mutex::new([0; 2]),
        kick: [Notify::new(), Notify::new()],
        progress: Notify::new(),
        failure: Mutex::new(None),
        failed: Notify::new(),
    });
    let mut tasks = JoinSet::new();
    if role == Role::Primary {
        for backup in 0..2 {
            tasks.spawn(replicate(node.clone(), backup));
        }
    }
    loop {
        tokio::select! {
            biased;
            () = node.failed.notified() => {
                let failure = lock(&node.failure).take();
                return Err(failure.unwrap_or_else(|| io::Error::other("failed")));
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                tasks.spawn(handle(node.clone(), stream));
            }
        }
        while let Some(done) = tasks.try_join_next() {
            if let Err(error) = done
                && error.is_panic()
            {
                std::panic::resume_unwind(error.into_panic());
            }
        }
    }
}

/// Asks both backups for their values from `from`, until both answer, and returns the
/// longest answer.
async fn fetch_longest<E: Env>(env: &E, config: &Config, from: u64) -> Vec<u64> {
    let mut answers: [Option<Vec<u64>>; 2] = [None, None];
    loop {
        for (answer, backup) in answers.iter_mut().zip(&config.backups) {
            if answer.is_none()
                && let Ok(Response::Values(values)) =
                    call(env, backup, &Request::Fetch { from }).await
            {
                *answer = Some(values);
            }
        }
        if let [Some(a), Some(b)] = answers {
            return if a.len() >= b.len() { a } else { b };
        }
        tokio::time::sleep(RETRY).await;
    }
}

impl<E: Env> Node<E> {
    /// Stops the process: see the module's documentation.
    fn fail(&self, error: io::Error) {
        lock(&self.failure).get_or_insert(error);
        self.failed.notify_one();
    }

    fn kick_replicators(&self) {
        if self.config.plant == Plant::HashOrder {
            for backup in planted_hash_order() {
                self.kick[backup].notify_one();
            }
        } else {
            for kick in &self.kick {
                kick.notify_one();
            }
        }
    }

    /// The primary's side of `Append`: the response, and whether to sync after sending it.
    async fn append(&self, value: u64) -> io::Result<(Response, bool)> {
        if self.role != Role::Primary {
            return Ok((Response::Busy, false));
        }
        let sync_now = self.config.bug != Bug::PrimaryAnswersBeforeSync;
        let index = {
            let _writing = self.writing.lock().await;
            let existing = lock(&self.values).iter().position(|&v| v == value);
            if let Some(index) = existing {
                index
            } else {
                self.log.append(&[value]).await?;
                if sync_now {
                    self.log.sync().await?;
                }
                let mut values = lock(&self.values);
                values.push(value);
                values.len() - 1
            }
        };
        self.kick_replicators();
        let held = async {
            loop {
                let progress = self.progress.notified();
                tokio::pin!(progress);
                progress.as_mut().enable();
                if lock(&self.acked).iter().any(|&len| len > index as u64) {
                    return;
                }
                progress.await;
            }
        };
        match tokio::time::timeout(CALL_TIMEOUT, held).await {
            Ok(()) => Ok((Response::Appended, !sync_now)),
            Err(_) => Ok((Response::Busy, !sync_now)),
        }
    }

    /// A backup's side of `Replicate`: the response, and whether to sync after sending it.
    async fn replicate_here(&self, start: u64, incoming: Vec<u64>) -> io::Result<(Response, bool)> {
        if self.role != Role::Backup {
            return Ok((Response::Busy, false));
        }
        let _writing = self.writing.lock().await;
        let mine = lock(&self.values).clone();
        let start = usize::try_from(start).map_err(|_| malformed())?;
        if start > mine.len() {
            return Ok((Response::Length(mine.len() as u64), false));
        }
        let overlap = (mine.len() - start).min(incoming.len());
        let matching = (0..overlap)
            .take_while(|&k| mine[start + k] == incoming[k])
            .count();
        let mut len = mine.len();
        if matching < overlap {
            // A record the primary doesn't have: follow the primary.
            len = start + matching;
            self.log.cut((len * RECORD_LEN) as u64).await?;
            lock(&self.values).truncate(len);
        }
        // Nothing is new if this backup holds more than the call carries.
        let new = incoming.get(len - start..).unwrap_or_default();
        let changed = len < mine.len() || !new.is_empty();
        if !new.is_empty() {
            self.log.append(new).await?;
        }
        let sync_now = changed && self.config.bug != Bug::BackupAcksBeforeSync;
        if sync_now {
            self.log.sync().await?;
        }
        let mut values = lock(&self.values);
        values.extend_from_slice(new);
        Ok((Response::Length(values.len() as u64), changed && !sync_now))
    }

    fn values_from(&self, from: u64) -> Vec<u64> {
        let values = lock(&self.values);
        let from = usize::try_from(from)
            .unwrap_or(usize::MAX)
            .min(values.len());
        values[from..].to_vec()
    }
}

/// Serves one connection: one request, one response.
async fn handle<E: Env>(node: Arc<Node<E>>, mut stream: StreamOf<E>) {
    let request = match tokio::time::timeout(CALL_TIMEOUT, receive(&mut stream)).await {
        Ok(Ok(bytes)) => Request::decode(&bytes),
        _ => return,
    };
    let outcome = match request {
        Ok(Request::Append(value)) => node.append(value).await,
        Ok(Request::Replicate { start, values }) => node.replicate_here(start, values).await,
        Ok(Request::Fetch { from }) => Ok((Response::Values(node.values_from(from)), false)),
        Err(_) => return,
    };
    match outcome {
        Ok((response, sync_after)) => {
            let body = response.encode();
            // The caller may have given up: nothing to do about it.
            let _ = tokio::time::timeout(CALL_TIMEOUT, send(&mut stream, &body)).await;
            if sync_after && let Err(error) = node.log.sync().await {
                node.fail(error);
            }
        }
        Err(error) => node.fail(error),
    }
}

/// The primary's replicator for one backup: pushes the records the backup lacks, and
/// learns how far the backup is.
async fn replicate<E: Env>(node: Arc<Node<E>>, backup: usize) {
    let to = node.config.backups[backup].clone();
    loop {
        let kicked = node.kick[backup].notified();
        let (start, values) = {
            let values = lock(&node.values);
            let start = usize::try_from(lock(&node.acked)[backup])
                .unwrap_or(usize::MAX)
                .min(values.len());
            let end = values.len().min(start + BATCH);
            (start as u64, values[start..end].to_vec())
        };
        if values.is_empty() {
            // Nothing to send: wait for a new record, or ask after a while how far the
            // backup is, as it may have lost records in a crash.
            let _ = tokio::time::timeout(HEARTBEAT, kicked).await;
            if lock(&node.values).len() as u64 > start {
                continue;
            }
        }
        match call(&node.env, &to, &Request::Replicate { start, values }).await {
            Ok(Response::Length(len)) => {
                lock(&node.acked)[backup] = len;
                node.progress.notify_waiters();
            }
            _ => tokio::time::sleep(RETRY).await,
        }
    }
}

// ----- the client -----

/// The pause between two appends.
fn pause<E: Env>(env: &E, plant: Plant) -> io::Result<Duration> {
    let draw = match plant {
        Plant::OsRandom => planted_os_random(),
        Plant::RealClock => planted_real_clock(),
        Plant::ProcessSeed => env.random_u64()? ^ planted_process_seed(),
        Plant::None | Plant::HashOrder => env.random_u64()?,
    };
    Ok(Duration::from_millis(1 + draw % 10))
}

#[allow(
    clippy::disallowed_types,
    reason = "planted non-determinism, that the determinism tests must detect"
)]
fn planted_process_seed() -> u64 {
    use std::hash::{BuildHasher, RandomState};
    static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SEED.get_or_init(|| RandomState::new().hash_one(0_u64))
}

/// The backups, in the order of a `HashMap` with the default hasher.
#[allow(
    clippy::disallowed_types,
    reason = "planted non-determinism, that the determinism tests must detect"
)]
fn planted_hash_order() -> Vec<usize> {
    use std::collections::HashMap;
    let order: HashMap<&str, usize> = BACKUPS.iter().copied().zip(0..).collect();
    order.into_values().collect()
}

#[allow(
    clippy::disallowed_methods,
    reason = "planted non-determinism, that the determinism tests must detect"
)]
fn planted_os_random() -> u64 {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).unwrap();
    u64::from_le_bytes(bytes)
}

#[allow(
    clippy::disallowed_methods,
    reason = "planted non-determinism, that the determinism tests must detect"
)]
fn planted_real_clock() -> u64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let nanos = since.map_or(0, |d| u64::from(d.subsec_nanos()));
    // Some systems' clocks tick in steps of 100 ns or 1 µs, so the low digits of a reading
    // can be the same every time: spread every bit of it over the draw.
    nanos.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32
}

/// Appends 1, 2, 3, … to the log, each until the primary acknowledges it, while
/// `keep_going` says so, and reports each acknowledged value to `acknowledged`.
pub(crate) async fn client<E: Env>(
    env: E,
    config: Config,
    mut keep_going: impl FnMut() -> bool,
    mut acknowledged: impl FnMut(u64),
) -> io::Result<()> {
    let mut value = 1;
    while keep_going() {
        if let Ok(Response::Appended) = call(&env, &config.primary, &Request::Append(value)).await {
            acknowledged(value);
            value += 1;
        }
        tokio::time::sleep(pause(&env, config.plant)?).await;
    }
    Ok(())
}

// ----- the invariant -----

/// Checks the invariant: every acknowledged value is in the primary's log, once, in order,
/// and every backup's log is a prefix of the primary's. Returns what is wrong, if anything.
pub(crate) fn violation(
    acknowledged: &[u64],
    primary: &[u64],
    backups: &[&[u64]],
) -> Option<String> {
    let mut last = None;
    for &value in acknowledged {
        let positions: Vec<usize> = primary
            .iter()
            .enumerate()
            .filter(|&(_, &v)| v == value)
            .map(|(i, _)| i)
            .collect();
        match positions[..] {
            [] => {
                return Some(format!(
                    "acknowledged value {value} is not in the primary's log"
                ));
            }
            [at] => {
                if last.is_some_and(|last| at < last) {
                    return Some(format!("acknowledged value {value} is out of order"));
                }
                last = Some(at);
            }
            _ => {
                return Some(format!(
                    "acknowledged value {value} is {} times in the primary's log",
                    positions.len()
                ));
            }
        }
    }
    for (name, backup) in BACKUPS.iter().zip(backups) {
        if !primary.starts_with(backup) {
            return Some(format!(
                "the log of {name} ({} values) is not a prefix of the primary's ({})",
                backup.len(),
                primary.len()
            ));
        }
    }
    None
}
