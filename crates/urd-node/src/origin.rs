//! The servers the daemon stands in for: for each, a client upstream, the watches of refs,
//! and for each of its repositories a cache and the fetches in flight.
//!
//! The cache of a repository of a server is a repository of `urd-local` in its own folder
//! ([`repo_cache_dir`](crate::repo_cache_dir)), opened at the first call that needs it and
//! closed at the daemon's stop. So what the daemon holds of a repository is held apart from
//! what it holds of any other, and a token trusted for one never reads another's from it.
//! It keeps objects in their namespaces, as the server does. It defers durability: what it
//! takes is seen at once, and made durable at a barrier a moment later, at most
//! [`BARRIER_EVERY`] after, or at the close; a crash between loses what was not made
//! durable, never makes what is durable wrong.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{OnceCell, Semaphore};
use urd_env::{Env, Fs};
use urd_local::{Local, OpenError};
use urd_rpc::RemoteClient;
use urd_store::{Namespace, ObjectBackend};
use urd_types::Hash;
use urd_types::object::ObjectType;

use crate::flight::{Expansions, Flights};
use crate::place::repo_cache_dir;
use crate::refs::Refs;

/// How long after a write the cache makes it durable, at most.
pub(crate) const BARRIER_EVERY: Duration = Duration::from_secs(1);

/// How often the connection to a server is checked while a call is under way, and how long
/// a check waits: a connection the network dropped in silence is closed after twice this at
/// most, and the next call opens another.
pub(crate) const KEEP_ALIVE: Duration = Duration::from_secs(20);

/// A server the daemon stands in for, or a cache of one of its repositories, opened once by
/// the first call that needs it.
type Opening<T> = Arc<OnceCell<Arc<T>>>;

/// The servers the daemon stands in for, opened as calls come.
pub(crate) struct Origins<E: Env> {
    env: E,
    dir: PathBuf,
    open: Mutex<BTreeMap<String, Opening<Origin<E>>>>,
    /// Closed at the daemon's stop: the watches and the barriers end.
    stopping: Arc<Semaphore>,
}

impl<E: Env> Origins<E> {
    /// None yet, for the daemon of the folder `dir`.
    pub(crate) fn new(env: E, dir: &Path) -> Self {
        Self {
            env,
            dir: dir.to_path_buf(),
            open: Mutex::default(),
            stopping: Arc::new(Semaphore::new(0)),
        }
    }

    /// The server of `origin`, opened if it was not: one opening at a time.
    pub(crate) async fn open(&self, origin: &str) -> Result<Arc<Origin<E>>, String> {
        let cell = {
            let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(open.entry(origin.to_owned()).or_default())
        };
        cell.get_or_try_init(|| async {
            Origin::open(&self.env, &self.dir, origin, &self.stopping)
        })
        .await
        .cloned()
    }

    /// The server of `origin`, if it was opened.
    pub(crate) fn opened(&self, origin: &str) -> Option<Arc<Origin<E>>> {
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.get(origin)?.get().cloned()
    }

    /// Ends the watches of refs and the barriers, at the daemon's stop.
    pub(crate) fn stop_watches(&self) {
        self.stopping.close();
    }

    /// Closes every cache, durably; the first failure.
    pub(crate) async fn close(&self) -> io::Result<()> {
        self.stopping.close();
        let opened: Vec<Arc<Origin<E>>> = {
            let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            open.values()
                .filter_map(|cell| cell.get().cloned())
                .collect()
        };
        let mut first = Ok(());
        for origin in opened {
            let closed = origin.close().await;
            if first.is_ok() {
                first = closed;
            }
        }
        first
    }
}

/// A server the daemon stands in for.
pub(crate) struct Origin<E: Env> {
    /// Its origin, as `https://host`.
    pub(crate) name: String,
    env: E,
    /// The daemon's folder.
    dir: PathBuf,
    /// A client of the server, of no repository: [`RemoteClient::at`] makes those of its
    /// repositories, over its connection.
    upstream: RemoteClient,
    /// The caches of its repositories, by name, opened as calls come.
    caches: Mutex<BTreeMap<String, Opening<RepoCache<E>>>>,
    /// The refs of its repositories, as their watches keep them.
    pub(crate) refs: Refs,
    /// Closed at the daemon's stop.
    pub(crate) stopping: Arc<Semaphore>,
}

impl<E: Env> Origin<E> {
    /// The server of `origin`, whose caches are in the daemon's folder `dir`.
    fn open(
        env: &E,
        dir: &Path,
        origin: &str,
        stopping: &Arc<Semaphore>,
    ) -> Result<Arc<Self>, String> {
        let upstream = RemoteClient::kept_alive(env, &format!("{origin}/-"), KEEP_ALIVE)
            .map_err(|error| format!("no client of {origin}: {error}"))?;
        Ok(Arc::new(Self {
            name: origin.to_owned(),
            env: env.clone(),
            dir: dir.to_path_buf(),
            upstream,
            caches: Mutex::default(),
            refs: Refs::default(),
            stopping: Arc::clone(stopping),
        }))
    }

    /// The cache of the repository `repo`, opened, or made, if it was not: one opening at
    /// a time.
    ///
    /// # Errors
    ///
    /// Why the cache does not open, as a call's error.
    pub(crate) async fn cache(
        &self,
        repo: &str,
    ) -> Result<Arc<RepoCache<E>>, connectrpc::ConnectError> {
        let cell = {
            let mut caches = self.caches.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(caches.entry(repo.to_owned()).or_default())
        };
        cell.get_or_try_init(|| RepoCache::open(self, repo))
            .await
            .cloned()
            .map_err(connectrpc::ConnectError::unavailable)
    }

    /// The cache of the repository `repo`, if it was opened.
    pub(crate) fn opened(&self, repo: &str) -> Option<Arc<RepoCache<E>>> {
        let caches = self.caches.lock().unwrap_or_else(PoisonError::into_inner);
        caches.get(repo)?.get().cloned()
    }

    /// Closes the caches of its repositories, durably; the first failure.
    async fn close(&self) -> io::Result<()> {
        let opened: Vec<Arc<RepoCache<E>>> = {
            let caches = self.caches.lock().unwrap_or_else(PoisonError::into_inner);
            caches
                .values()
                .filter_map(|cell| cell.get().cloned())
                .collect()
        };
        let mut first = Ok(());
        for cache in opened {
            if let Err(error) = cache.cache.close().await {
                tracing::warn!(origin = %self.name, repo = %cache.repo, %error, "a cache failed to close");
                if first.is_ok() {
                    first = Err(io::Error::other(format!(
                        "the cache of {} of {} failed to close: {error}",
                        cache.repo, self.name
                    )));
                }
            }
        }
        first
    }

    /// A client of the repository `repo` of the server, with `token`.
    pub(crate) fn client(
        &self,
        repo: &str,
        token: Option<&urd_auth::Token>,
    ) -> Result<RemoteClient, connectrpc::ConnectError> {
        let client = self.upstream.at(repo).map_err(|error| {
            connectrpc::ConnectError::invalid_argument(format!("no repository's name: {error}"))
        })?;
        Ok(match token {
            Some(token) => client.with_token(token),
            None => client,
        })
    }
}

/// The cache of a repository of a server, and what is in flight upstream for it.
pub(crate) struct RepoCache<E: Env> {
    /// The server's origin, for the log.
    origin: String,
    /// The repository's name.
    pub(crate) repo: String,
    /// The cache.
    pub(crate) cache: Local<E>,
    /// The objects in flight upstream.
    pub(crate) flights: Flights,
    /// The expansions in flight upstream.
    pub(crate) expansions: Expansions,
    /// Whether the cache took writes since its last barrier.
    dirty: Arc<AtomicBool>,
}

impl<E: Env> RepoCache<E> {
    /// The cache of the repository `repo` of the server `origin`, opened, or made.
    async fn open(origin: &Origin<E>, repo: &str) -> Result<Arc<Self>, String> {
        let path = repo_cache_dir(&origin.dir, &origin.name, repo);
        let cache = open_cache(&origin.env, &path).await.map_err(|error| {
            format!(
                "the cache of {repo} of {} does not open: {error}",
                origin.name
            )
        })?;
        let dirty = Arc::new(AtomicBool::new(false));
        tokio::spawn(barriers(
            cache.clone(),
            Arc::clone(&dirty),
            Arc::clone(&origin.stopping),
        ));
        Ok(Arc::new(Self {
            origin: origin.name.clone(),
            repo: repo.to_owned(),
            cache,
            flights: Flights::default(),
            expansions: Expansions::default(),
            dirty,
        }))
    }

    /// Notes that the cache took a write, for the next barrier.
    pub(crate) fn wrote(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Keeps the object `id`, of type `ty`, whose bytes are `bytes` and which came in
    /// `frame`, checked, in the namespace `ns`; a failure is logged, and leaves the cache
    /// without it.
    pub(crate) async fn keep(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Vec<u8>,
    ) {
        let kept = self.cache.put_frame_in(ns, ty, id, bytes, frame).await;
        self.wrote();
        if let Err(error) = kept {
            tracing::warn!(origin = %self.origin, repo = %self.repo, %id, %error, "the cache did not keep an object");
        }
    }

    /// Whether the cache holds `id` in the public namespace.
    pub(crate) async fn holds(&self, id: Hash) -> bool {
        self.cache.has(id).await.unwrap_or(false)
    }
}

/// The cache in `path`, opened, or made if it was not.
async fn open_cache<E: Env>(env: &E, path: &Path) -> Result<Local<E>, OpenError> {
    let options = || urd_local::Options::default().with_defer(true);
    match Local::open(env.clone(), path, options()).await {
        Ok(cache) => Ok(cache),
        Err(OpenError::NotARepository { .. }) => {
            let (fs, parent) = (env.fs().clone(), path.parent().map(Path::to_path_buf));
            if let Some(parent) = parent {
                env.blocking(move || fs.create_dir_all(&parent))
                    .await
                    .map_err(|error| OpenError::Io {
                        path: path.to_path_buf(),
                        error: Arc::new(error),
                    })?;
            }
            match Local::init(env.clone(), path, options()).await {
                Err(OpenError::Exists { .. }) => Local::open(env.clone(), path, options()).await,
                made => made,
            }
        }
        Err(error) => Err(error),
    }
}

/// Makes what `cache` took durable every [`BARRIER_EVERY`], if it took anything, until
/// `stopping` is closed.
async fn barriers<E: Env>(cache: Local<E>, dirty: Arc<AtomicBool>, stopping: Arc<Semaphore>) {
    loop {
        tokio::select! {
            biased;
            _ = stopping.acquire() => return,
            () = tokio::time::sleep(BARRIER_EVERY) => {}
        }
        if dirty.swap(false, Ordering::Relaxed)
            && let Err(error) = cache.barrier().await
        {
            tracing::warn!(%error, "a barrier of a cache failed");
            return;
        }
    }
}
