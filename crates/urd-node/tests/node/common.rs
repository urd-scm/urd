//! What the tests of the daemon share: a daemon in the test's process, a server of a random
//! tree that checks tokens, and the checks of what a fetch wrote.

#![allow(dead_code, reason = "each test uses a part of the helpers")]

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::oneshot;
use urd_auth::{Grant, Op, Repos, RootKey, Token, Verifier};
use urd_env::{Env, Listener, Net, RealEnv};
use urd_node::{Found, Node, NodeOptions, NodeView};
use urd_rpc::{Guard, RemoteClient, ServiceOptions};
use urd_store::{MemObjects, ObjectBackend};

use crate::rpc::trees::{Counting, Made};
use crate::rpc::{Repo, Server, Stores};

/// A daemon serving on the loopback of `env`, until it is stopped or dropped.
pub(crate) struct Daemon<E: Env> {
    pub(crate) env: E,
    pub(crate) dir: PathBuf,
    pub(crate) found: Found,
    pub(crate) view: NodeView<E>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<Result<(), urd_node::NodeError>>>,
}

impl<E: Env> Daemon<E> {
    /// A daemon whose folder is `dir`, with `options`, serving on a free port of the
    /// loopback once this returns.
    pub(crate) async fn start(env: &E, dir: &Path, options: NodeOptions) -> Self {
        let node = Node::open(env.clone(), dir, options).await.unwrap();
        let view = node.view();
        let listener = env.net().bind(0).await.unwrap();
        let port = listener.local_port().unwrap();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(node.run(listener, async move {
            drop(stopped.await);
        }));
        // The daemon writes where it is before it serves; one that ended first never will.
        let found = loop {
            if let Some(found) = urd_node::find(env, dir).await.unwrap()
                && found.port == port
            {
                break found;
            }
            assert!(!task.is_finished(), "the daemon ended before it served");
            tokio::time::sleep(Duration::from_millis(1)).await;
        };
        Self {
            env: env.clone(),
            dir: dir.to_path_buf(),
            found,
            view,
            stop: Some(stop),
            task: Some(task),
        }
    }

    /// A client of the repository at `url`, through the daemon, with no token.
    pub(crate) fn client(&self, url: &str) -> RemoteClient {
        urd_node::client(&self.env, &self.found, url).unwrap()
    }

    /// Stops the daemon, and waits for its stop to end.
    pub(crate) async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            stop.send(()).ok();
        }
        if let Some(task) = self.task.take() {
            task.await.unwrap().unwrap();
        }
    }
}

impl<E: Env> Drop for Daemon<E> {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.send(()).ok();
        }
    }
}

/// The default options of a daemon.
pub(crate) fn options() -> NodeOptions {
    NodeOptions::default()
}

/// A server on the loopback of two repositories, `mono` and `other`, both holding the
/// objects of `made` in one store that counts what is read of it, and checking the tokens
/// of its key on every call.
pub(crate) struct Guarded {
    pub(crate) env: RealEnv,
    pub(crate) key: RootKey,
    pub(crate) verifier: Arc<Verifier>,
    pub(crate) store: Counting<MemObjects>,
    pub(crate) server: Server,
    pub(crate) mono: Repo<RealEnv>,
}

impl Guarded {
    pub(crate) async fn start(made: &Made) -> Self {
        let env = RealEnv::new();
        let key = RootKey::generate(&env).unwrap();
        let verifier = Arc::new(Verifier::new(key.public()));
        let store = Counting::new(MemObjects::new());
        made.put_into(&store).await;
        let mono = Repo::new(env.clone()).await;
        let other = Repo::new(env.clone()).await;
        let stores = Stores::new(vec![
            ("mono", Arc::clone(&mono.engine), store.clone()),
            ("other", Arc::clone(&other.engine), store.clone()),
        ]);
        let options = ServiceOptions::default().with_interceptor(Arc::new(Guard::repositories(
            env.clone(),
            Arc::clone(&verifier),
        )));
        let server = Server::with_router(&env, urd_rpc::router_with(stores, &options)).await;
        Self {
            env,
            key,
            verifier,
            store,
            server,
            mono,
        }
    }

    /// A token of `repos` that allows `op`, for an hour.
    pub(crate) fn token(&self, repos: Repos, op: Op) -> Token {
        self.key
            .mint(
                &self.env,
                &Grant {
                    user: "ada".to_owned(),
                    repos,
                    op,
                    expires: self.env.now() + Duration::from_hours(1),
                },
            )
            .unwrap()
    }

    /// The URL of the repository `name`.
    pub(crate) fn url(&self, name: &str) -> String {
        self.server.url(name)
    }
}

/// A token's repositories: `mono` alone.
pub(crate) fn mono() -> Repos {
    Repos::One("mono".to_owned())
}

/// Checks that `store` holds every object of `made`, with its bytes.
pub(crate) async fn holds_all<B: ObjectBackend>(store: &B, made: &Made) {
    for (id, (ty, bytes)) in &made.objects {
        let stored = store.get(*id).await.unwrap();
        let stored = stored.unwrap_or_else(|| panic!("{id} was not fetched"));
        assert_eq!((stored.ty, &stored.bytes), (*ty, bytes), "{id}");
    }
}

/// How many times each id is in `ids`.
pub(crate) fn counted(ids: Vec<urd_types::Hash>) -> BTreeMap<urd_types::Hash, usize> {
    let mut counts = BTreeMap::new();
    for id in ids {
        *counts.entry(id).or_insert(0) += 1;
    }
    counts
}

/// Waits until `check` holds, trying every millisecond for at most `limit`; whether it did.
pub(crate) async fn until<F, Fut>(limit: Duration, mut check: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let start = tokio::time::Instant::now();
    loop {
        if check().await {
            return true;
        }
        if start.elapsed() > limit {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}
