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

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use tokio::sync::oneshot;
use urd_engine::{Engine, Initialised, RepoApi};
use urd_env::{Env, Listener, Net, RealEnv};
use urd_meta::{KeyRange, MemMeta, MetaBackend};
use urd_rpc::RemoteClient;
use urd_store::MemObjects;
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind, Person, Timestamp};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::RepoPath;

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
