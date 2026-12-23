//! The servers the daemon stands in for: for each, a client upstream, a cache, the fetches
//! in flight and the watches of refs.
//!
//! The cache of a server is a repository of `urd-local` in its own folder
//! ([`cache_dir`](crate::cache_dir)), opened at the first call for that server and closed at
//! the daemon's stop. It defers durability: what it takes is seen at once, and made durable
//! at a barrier a moment later, at most [`BARRIER_EVERY`] after, or at the close; a crash
//! between loses what was not made durable, never makes what is durable wrong.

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
use urd_store::ObjectBackend;
use urd_types::Hash;
use urd_types::object::ObjectType;

use crate::flight::{Expansions, Flights};
use crate::place::cache_dir;
use crate::refs::Refs;

/// How long after a write the cache makes it durable, at most.
pub(crate) const BARRIER_EVERY: Duration = Duration::from_secs(1);

/// How often the connection to a server is checked while a call is under way, and how long
/// a check waits: a connection the network dropped in silence is closed after twice this at
/// most, and the next call opens another.
pub(crate) const KEEP_ALIVE: Duration = Duration::from_secs(20);

/// A server the daemon stands in for, opened once by the first call that needs it.
type Opening<E> = Arc<OnceCell<Arc<Origin<E>>>>;

/// The servers the daemon stands in for, opened as calls come.
pub(crate) struct Origins<E: Env> {
    env: E,
    dir: PathBuf,
    open: Mutex<BTreeMap<String, Opening<E>>>,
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
        cell.get_or_try_init(|| Origin::open(&self.env, &self.dir, origin, &self.stopping))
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
            if let Err(error) = origin.cache.close().await {
                tracing::warn!(origin = %origin.name, %error, "a cache failed to close");
                if first.is_ok() {
                    first = Err(io::Error::other(format!(
                        "the cache of {} failed to close: {error}",
                        origin.name
                    )));
                }
            }
        }
        first
    }
}

/// A server the daemon stands in for.
pub(crate) struct Origin<E: Env> {
    /// Its origin, as `https://host`.
    pub(crate) name: String,
    /// A client of the server, of no repository: [`RemoteClient::at`] makes those of its
    /// repositories, over its connection.
    upstream: RemoteClient,
    /// The cache.
    pub(crate) cache: Local<E>,
    /// The objects in flight upstream.
    pub(crate) flights: Flights,
    /// The expansions in flight upstream.
    pub(crate) expansions: Expansions,
    /// The refs of its repositories, as their watches keep them.
    pub(crate) refs: Refs,
    /// Closed at the daemon's stop.
    pub(crate) stopping: Arc<Semaphore>,
    /// Whether the cache took writes since its last barrier.
    dirty: Arc<AtomicBool>,
}

impl<E: Env> Origin<E> {
    /// The server of `origin`, its cache in the daemon's folder `dir` opened, or made.
    async fn open(
        env: &E,
        dir: &Path,
        origin: &str,
        stopping: &Arc<Semaphore>,
    ) -> Result<Arc<Self>, String> {
        let upstream = RemoteClient::kept_alive(env, &format!("{origin}/-"), KEEP_ALIVE)
            .map_err(|error| format!("no client of {origin}: {error}"))?;
        let path = cache_dir(dir, origin);
        let cache = open_cache(env, &path)
            .await
            .map_err(|error| format!("the cache of {origin} does not open: {error}"))?;
        let dirty = Arc::new(AtomicBool::new(false));
        tokio::spawn(barriers(
            cache.clone(),
            Arc::clone(&dirty),
            Arc::clone(stopping),
        ));
        Ok(Arc::new(Self {
            name: origin.to_owned(),
            upstream,
            cache,
            flights: Flights::default(),
            expansions: Expansions::default(),
            refs: Refs::default(),
            stopping: Arc::clone(stopping),
            dirty,
        }))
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

    /// Notes that the cache took a write, for the next barrier.
    pub(crate) fn wrote(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Keeps the object `id`, of type `ty`, whose bytes are `bytes` and which came in
    /// `frame`, checked; a failure is logged, and leaves the cache without it.
    pub(crate) async fn keep(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>, frame: Vec<u8>) {
        let kept = self.cache.put_frame(ty, id, bytes, frame).await;
        self.wrote();
        if let Err(error) = kept {
            tracing::warn!(origin = %self.name, %id, %error, "the cache did not keep an object");
        }
    }

    /// Whether the cache holds `id`.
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
