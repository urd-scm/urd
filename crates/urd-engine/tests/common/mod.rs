//! What the tests of this crate share: a clock the tests set, changesets made by hand, the
//! model of the files of a changeset and of a history, and stores that count, wait, fail or
//! hide.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers, each test file uses a part of them, and they may panic on bad fixtures"
)]

pub mod bare;
pub mod files;
pub mod history;
pub mod rules;
pub mod stores;

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use urd_derive::Refusal as TreeRefusal;
use urd_engine::{Engine, Error, Initialised, Refusal, RepoApi, WorkspaceName};
use urd_env::{Boot, Env, RealEnv};
use urd_meta::{KeyRange, MemMeta, MetaBackend};
use urd_store::{MemObjects, ObjectBackend, ObjectBackendExt};
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind, Person, Timestamp};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::RepoPath;
use urd_types::shard::NewObject;

/// 2026-01-01 00:00:00 UTC, in milliseconds since the Unix epoch.
pub const EPOCH_MILLIS: i64 = 1_767_225_600_000;

/// An environment whose clock says what the test sets, and the real one for the rest,
/// which the engine never uses.
#[derive(Clone)]
pub struct Clock {
    real: RealEnv,
    now: Arc<Mutex<SystemTime>>,
    /// How far the clock moves at each reading: nothing unless the test says.
    tick: Arc<Mutex<Duration>>,
}

impl Clock {
    /// A clock at [`EPOCH_MILLIS`].
    pub fn new() -> Self {
        Self {
            real: RealEnv::new(),
            now: Arc::new(Mutex::new(
                UNIX_EPOCH + Duration::from_millis(EPOCH_MILLIS.unsigned_abs()),
            )),
            tick: Arc::default(),
        }
    }

    /// Moves the clock `step` forward at each reading from now on; zero stops it again.
    pub fn tick(&self, step: Duration) {
        *self.tick.lock().unwrap() = step;
    }

    /// Sets the clock to `millis` since the Unix epoch (before it, if negative).
    pub fn set(&self, millis: i64) {
        let at = if millis >= 0 {
            UNIX_EPOCH + Duration::from_millis(millis.unsigned_abs())
        } else {
            UNIX_EPOCH - Duration::from_millis(millis.unsigned_abs())
        };
        *self.now.lock().unwrap() = at;
    }
}

impl Env for Clock {
    type Fs = <RealEnv as Env>::Fs;
    type Net = <RealEnv as Env>::Net;

    fn now(&self) -> SystemTime {
        let mut now = self.now.lock().unwrap();
        let read = *now;
        *now += *self.tick.lock().unwrap();
        read
    }

    fn fill_random(&self, buf: &mut [u8]) -> io::Result<()> {
        self.real.fill_random(buf)
    }

    fn fs(&self) -> &Self::Fs {
        self.real.fs()
    }

    fn net(&self) -> &Self::Net {
        self.real.net()
    }

    fn boot(&self) -> io::Result<Boot> {
        self.real.boot()
    }

    fn blocking<T, F>(&self, work: F) -> impl Future<Output = T> + Send
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.real.blocking(work)
    }
}

/// Runs `future` to its end on a runtime of its own.
pub fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(future)
}

/// Runs `future` as [`run`] does, within `limit`. Past it the test program stops, failed,
/// rather than hang: a loop that never ends, as a copy of a region that never finishes,
/// never yields to a timer of the runtime, so only another thread sees it.
pub fn run_within<T>(limit: Duration, future: impl Future<Output = T>) -> T {
    let (done, watched) = mpsc::channel::<()>();
    #[allow(
        clippy::disallowed_methods,
        reason = "the watch must run beside the runtime that may never yield"
    )]
    std::thread::spawn(move || {
        if watched.recv_timeout(limit) == Err(RecvTimeoutError::Timeout) {
            eprintln!("a test ran past {limit:?}: stopped");
            std::process::exit(101);
        }
    });
    let answer = run(future);
    drop(done);
    answer
}

/// The engine of the tests: over the stores in memory.
pub type MemEngine = Engine<Clock, MemObjects, MemMeta>;

/// A repository in memory, made: its engine, its clock and its stores.
pub struct Repo {
    pub engine: MemEngine,
    pub clock: Clock,
    pub objects: MemObjects,
    pub meta: MemMeta,
}

impl Repo {
    pub async fn new() -> Self {
        let (clock, objects, meta) = (Clock::new(), MemObjects::new(), MemMeta::new());
        let (engine, made) = Engine::init(clock.clone(), objects.clone(), meta.clone())
            .await
            .unwrap();
        assert_eq!(made, Initialised::Made);
        Self {
            engine,
            clock,
            objects,
            meta,
        }
    }

    /// Every key and value of the metadata store, with its version.
    pub async fn dump(&self) -> Vec<(Vec<u8>, Vec<u8>, u64)> {
        dump(&self.meta).await
    }
}

/// Every key and value of `meta`, with its version.
pub async fn dump<M: MetaBackend>(meta: &M) -> Vec<(Vec<u8>, Vec<u8>, u64)> {
    meta.scan(KeyRange::all(), usize::MAX)
        .await
        .unwrap()
        .value
        .into_iter()
        .map(|(key, entry)| (key, entry.value, entry.version))
        .collect()
}

pub fn default_ws() -> WorkspaceName {
    WorkspaceName::default_workspace()
}

pub fn ws(name: &str) -> WorkspaceName {
    WorkspaceName::new(name).unwrap()
}

pub fn path(text: &str) -> RepoPath {
    RepoPath::new(text).unwrap()
}

/// The contents numbered `n`: a few bytes that say so.
pub fn content(n: u64) -> Vec<u8> {
    format!("contents {n}\n").into_bytes()
}

/// The change that writes `bytes` at a path, as a regular file.
pub fn write(bytes: &[u8]) -> FileChange {
    FileChange::Change {
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
        copy_from: None,
    }
}

/// The change that writes `bytes`, copied from `from` in `parent`.
pub fn copy(bytes: &[u8], from: &str, parent: ChangesetId) -> FileChange {
    FileChange::Change {
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
        copy_from: Some((path(from), parent)),
    }
}

/// File changes from `(path, change)` pairs.
pub fn changes<'a>(
    changes: impl IntoIterator<Item = (&'a str, FileChange)>,
) -> BTreeMap<RepoPath, FileChange> {
    changes
        .into_iter()
        .map(|(text, change)| (path(text), change))
        .collect()
}

/// A changeset with `parents` and `changes`, at time `millis`, inline: the changes must
/// fit.
pub fn changeset(
    parents: &[ChangesetId],
    changes: BTreeMap<RepoPath, FileChange>,
    millis: i64,
) -> Changeset {
    let author = Person {
        name: "Ada".into(),
        email: "ada@example.com".into(),
    };
    let mut changeset = Changeset::new(
        author,
        Timestamp {
            millis,
            offset_minutes: 0,
        },
    );
    changeset.parents = parents.to_vec();
    changeset.file_changes = FileChanges::Inline(changes);
    changeset
}

/// The bytes and the id of `changeset`.
pub fn encoded(changeset: &Changeset) -> (Vec<u8>, ChangesetId) {
    let bytes = changeset.to_bytes();
    let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
    (bytes, id)
}

/// The changes of a changeset with `parents`, sharded or inline as their size says, and the
/// nodes of the sharded list, encoded.
pub fn build_changes(
    parents: &[ChangesetId],
    changes: &BTreeMap<RepoPath, FileChange>,
) -> (FileChanges, Vec<NewObject>) {
    let mut nodes = Vec::new();
    let built = FileChanges::build(parents, changes, |node| nodes.push(node)).unwrap();
    (built.file_changes, nodes)
}

/// Puts `contents` through `engine`, a call per thousand.
pub async fn put_all<A: RepoApi>(engine: &A, contents: &[Vec<u8>]) {
    for chunk in contents.chunks(1_000) {
        engine.put_contents(chunk.to_vec()).await.unwrap();
    }
}

/// Puts `contents` through the store directly.
pub async fn put_contents<B: ObjectBackend>(store: &B, contents: &[Vec<u8>]) {
    for bytes in contents {
        store.put_content(bytes.clone()).await.unwrap();
    }
}

/// The refusal in `result`, which must be one.
pub fn refusal<T: std::fmt::Debug>(result: Result<T, Error>) -> Refusal {
    match result {
        Err(Error::Refused(refusal)) => refusal,
        other => panic!("not a refusal: {other:?}"),
    }
}

/// The refusal of changeset `index`, `id`, of a batch, for `why`.
pub fn refused(index: usize, id: ChangesetId, why: urd_engine::ChangesetRefusal) -> Refusal {
    Refusal::Changeset {
        index,
        id,
        why: Box::new(why),
    }
}

/// The refusal of the tree of changeset `index`, `id`.
pub fn tree_refused(index: usize, id: ChangesetId, why: TreeRefusal) -> Refusal {
    refused(index, id, urd_engine::ChangesetRefusal::Tree(why))
}

/// `why`, its conflicts without their context, which the tests of contexts compare apart.
pub fn without_context(why: urd_engine::LandRefusal) -> urd_engine::LandRefusal {
    match why {
        urd_engine::LandRefusal::Conflicts(conflicts) => urd_engine::LandRefusal::Conflicts(
            conflicts
                .into_iter()
                .map(|mut conflict| {
                    conflict.context = None;
                    conflict
                })
                .collect(),
        ),
        other => other,
    }
}
