//! What the tests of this crate share: repositories in memory, a server of them on the
//! loopback, and changesets made by hand.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers, each test file uses a part of them, and they may panic on bad fixtures"
)]

pub mod fake;
pub mod trees;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::oneshot;
use urd_engine::{Engine, Initialised, RepoApi};
use urd_env::{EntryKind, Env, Fs, Listener, Net, RealEnv};
use urd_meta::{KeyRange, MemMeta, MetaBackend};
use urd_rpc::{ObjectStore, RefFeed, RemoteClient, Resolve, WorkspaceFeed};
use urd_store::{MemObjects, ObjectBackend};
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind, Person, Timestamp};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::RepoPath;

/// An environment whose clock stands still at 2026-01-02, and `E` for the rest: two
/// engines in it make the same changesets of the same land, whenever each lands.
#[derive(Clone)]
pub struct Frozen<E>(pub E);

/// When a [`Frozen`] clock stands, in milliseconds since the Unix epoch.
pub const FROZEN_MILLIS: u64 = 1_767_312_000_000;

impl<E: Env> Env for Frozen<E> {
    type Fs = E::Fs;
    type Net = E::Net;

    fn now(&self) -> std::time::SystemTime {
        std::time::UNIX_EPOCH + std::time::Duration::from_millis(FROZEN_MILLIS)
    }

    fn fill_random(&self, buf: &mut [u8]) -> std::io::Result<()> {
        self.0.fill_random(buf)
    }

    fn fs(&self) -> &Self::Fs {
        self.0.fs()
    }

    fn net(&self) -> &Self::Net {
        self.0.net()
    }

    fn boot(&self) -> std::io::Result<urd_env::Boot> {
        self.0.boot()
    }

    fn blocking<T, F>(&self, work: F) -> impl Future<Output = T> + Send
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.0.blocking(work)
    }
}

/// The engine of the tests: over stores in memory, in any environment.
pub type MemEngine<E> = Engine<E, MemObjects, MemMeta>;

/// A repository in memory: its engine and its stores.
pub struct Repo<E: Env> {
    pub engine: Arc<MemEngine<E>>,
    pub objects: MemObjects,
    pub meta: MemMeta,
}

impl<E: Env> Repo<E> {
    /// A new repository in `env`.
    pub async fn new(env: E) -> Self {
        let (objects, meta) = (MemObjects::new(), MemMeta::new());
        let (engine, made) = Engine::init(env, objects.clone(), meta.clone())
            .await
            .unwrap();
        assert_eq!(made, Initialised::Made);
        Self {
            engine: Arc::new(engine),
            objects,
            meta,
        }
    }

    /// Every key and value of the state, with its version.
    pub async fn dump(&self) -> Vec<(Vec<u8>, Vec<u8>, u64)> {
        self.meta
            .scan(KeyRange::all(), usize::MAX)
            .await
            .unwrap()
            .value
            .into_iter()
            .map(|(key, entry)| (key, entry.value, entry.version))
            .collect()
    }

    /// The objects held, as many as there are of each kind.
    pub fn counts(&self) -> String {
        format!("{:?}", self.objects.counts())
    }
}

/// A server on the loopback, of the repositories it was given, until it is dropped.
pub struct Server {
    /// The port it listens on.
    pub port: u16,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Server {
    /// Serves `repos`, by name, on a free port of the loopback of `env`.
    pub async fn start<A: RepoApi + 'static>(env: &RealEnv, repos: Vec<(&str, Arc<A>)>) -> Self {
        let repos: BTreeMap<String, Arc<A>> = repos
            .into_iter()
            .map(|(name, repo)| (name.to_owned(), repo))
            .collect();
        let router = urd_rpc::router(move |name: &str| repos.get(name).cloned());
        Self::with_router(env, router).await
    }

    /// Serves `repos`, by name, with their stores of objects, on a free port of the loopback
    /// of `env`.
    pub async fn with_objects<A, B>(env: &RealEnv, repos: Vec<(&str, Arc<A>, B)>) -> Self
    where
        A: RepoApi + 'static,
        B: ObjectBackend,
    {
        let router = urd_rpc::router(Stores::new(repos));
        Self::with_router(env, router).await
    }

    /// Serves `router` on a free port of the loopback of `env`.
    pub async fn with_router(env: &RealEnv, router: axum::Router) -> Self {
        let listener = env.net().bind(0).await.unwrap();
        let port = listener.local_port().unwrap();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(urd_rpc::serve(listener, router, async move {
            drop(stopped.await);
        }));
        Self {
            port,
            stop: Some(stop),
            task: Some(task),
        }
    }

    /// The URL of the repository `name` on this server.
    pub fn url(&self, name: &str) -> String {
        format!("http://127.0.0.1:{}/{name}", self.port)
    }

    /// A client of the repository `name` on this server.
    pub fn client(&self, env: &RealEnv, name: &str) -> RemoteClient {
        RemoteClient::new(env, &self.url(name)).unwrap()
    }

    /// Stops the server, and waits for the calls under way to end.
    pub async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            stop.send(()).ok();
        }
        if let Some(task) = self.task.take() {
            task.await.unwrap();
        }
    }
}

/// Repositories by name, each with its store of objects, for the service of objects, the
/// feed of its refs, for the watch of refs, and the feed of its workspaces if it was given
/// one, for the watch of workspaces.
pub struct Stores<A> {
    repos: BTreeMap<String, (Arc<A>, ObjectStore, RefFeed)>,
    workspaces: BTreeMap<String, WorkspaceFeed>,
}

impl<A> Stores<A> {
    pub fn new<B: ObjectBackend>(repos: Vec<(&str, Arc<A>, B)>) -> Self {
        Self {
            repos: repos
                .into_iter()
                .map(|(name, repo, store)| {
                    (
                        name.to_owned(),
                        (repo, ObjectStore::new(store), RefFeed::new()),
                    )
                })
                .collect(),
            workspaces: BTreeMap::new(),
        }
    }

    /// The same, with `feed` the feed of the workspaces of the repository `name`: its
    /// engine must tell it of each move.
    #[must_use]
    pub fn with_workspace_feed(mut self, name: &str, feed: WorkspaceFeed) -> Self {
        self.workspaces.insert(name.to_owned(), feed);
        self
    }

    /// The feed of the refs of the repository `name`.
    pub fn feed(&self, name: &str) -> RefFeed {
        self.repos[name].2.clone()
    }
}

impl<A: RepoApi + 'static> Resolve for Stores<A> {
    type Repo = A;

    fn resolve(&self, name: &str) -> Option<Arc<A>> {
        self.repos.get(name).map(|(repo, _, _)| Arc::clone(repo))
    }

    fn objects(&self, name: &str) -> Option<ObjectStore> {
        self.repos.get(name).map(|(_, store, _)| store.clone())
    }

    fn ref_feed(&self, name: &str) -> Option<RefFeed> {
        self.repos.get(name).map(|(_, _, feed)| feed.clone())
    }

    fn workspace_feed(&self, name: &str) -> Option<WorkspaceFeed> {
        self.workspaces.get(name).cloned()
    }
}

/// A new, empty directory under the build's own temporary directory, removed when dropped.
pub struct Scratch {
    pub dir: PathBuf,
}

impl Scratch {
    pub fn new() -> Self {
        let env = RealEnv::new();
        let mut name = String::from("urd-rpc-");
        for byte in &env.random_u64().unwrap().to_le_bytes()[..6] {
            write!(name, "{byte:02x}").unwrap();
        }
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        env.fs().create_dir_all(&dir).unwrap();
        Self { dir }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        remove_tree(&RealEnv::new(), &self.dir);
    }
}

/// Removes `dir` and everything in it, as far as it can.
fn remove_tree(env: &RealEnv, dir: &Path) {
    let Ok(entries) = env.fs().read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = dir.join(&entry.name);
        match entry.kind {
            EntryKind::Dir => remove_tree(env, &path),
            EntryKind::File | EntryKind::Symlink | EntryKind::Other => {
                let _ = env.fs().remove_file(&path);
            }
        }
    }
    let _ = env.fs().remove_dir(dir);
}

/// Runs `future` to its end on a runtime of its own, with the real network.
pub fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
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

/// The id that `bytes` would have as a changeset.
pub fn encoded_id(bytes: &[u8]) -> ChangesetId {
    ChangesetId::from_hash(ObjectType::Changeset.hash(bytes))
}
