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
//!
//! A cache is held by every call that uses it, from its start to the end of its answer, and
//! by the fetches in flight for it: a cache that nothing holds may be evicted
//! ([`crate::room`]), closed and removed, and the next call opens a new one in its place.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{OnceCell, Semaphore};
use tokio::task::JoinHandle;
use urd_engine::WorkspaceName;
use urd_env::{Env, Fs};
use urd_local::{Local, OpenError};
use urd_rpc::RemoteClient;
use urd_store::{Namespace, ObjectBackend};
use urd_types::Hash;
use urd_types::object::ObjectType;

use crate::flight::{Expansions, Flights};
use crate::place::{cache_dir, repo_cache_dir};
use crate::refs::Refs;
use crate::room::{self, Room};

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
    pub(crate) env: E,
    /// The daemon's folder.
    pub(crate) dir: PathBuf,
    open: Mutex<BTreeMap<String, Opening<Origin<E>>>>,
    /// Closed at the daemon's stop: the watches, the barriers and the passes end.
    pub(crate) stopping: Arc<Semaphore>,
    /// The bound of the caches.
    pub(crate) room: Arc<Room>,
}

/// What [`Origins::take_idle`] found of a cache.
pub(crate) enum Taken<E: Env> {
    /// Opened, and held by nothing: taken out of its server's caches, for its eviction.
    Idle(Arc<RepoCache<E>>),
    /// Held by a call, being opened, or used since the time given.
    Busy,
    /// Not opened.
    Closed,
}

impl<E: Env> Origins<E> {
    /// None yet, for the daemon of the folder `dir`, whose caches take at most `limit`
    /// bytes.
    pub(crate) fn new(env: E, dir: &Path, limit: u64) -> Self {
        Self {
            room: Arc::new(Room::new(limit, env.clone())),
            env,
            dir: dir.to_path_buf(),
            open: Mutex::default(),
            stopping: Arc::new(Semaphore::new(0)),
        }
    }

    /// The servers opened.
    fn opened_all(&self) -> Vec<Arc<Origin<E>>> {
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.values()
            .filter_map(|cell| cell.get().cloned())
            .collect()
    }

    /// When each opened cache was last used, by its folder.
    pub(crate) fn used(&self) -> BTreeMap<PathBuf, u64> {
        let mut used = BTreeMap::new();
        for origin in self.opened_all() {
            for cache in origin.opened_caches() {
                used.insert(cache.path.clone(), cache.used.load(Ordering::Relaxed));
            }
        }
        used
    }

    /// Writes in the folder of each opened cache when it was last used, if that changed
    /// since it was last written. A failure is logged.
    pub(crate) async fn save_used(&self) {
        let changed: Vec<(PathBuf, u64)> = self
            .opened_all()
            .iter()
            .flat_map(|origin| origin.opened_caches())
            .filter_map(|cache| {
                let used = cache.used.load(Ordering::Relaxed);
                (cache.saved.swap(used, Ordering::Relaxed) != used)
                    .then(|| (cache.path.clone(), used))
            })
            .collect();
        if changed.is_empty() {
            return;
        }
        let fs = self.env.fs().clone();
        let written = self
            .env
            .blocking(move || {
                for (path, used) in changed {
                    room::write_used(&fs, &path, used)?;
                }
                Ok::<_, io::Error>(())
            })
            .await;
        if let Err(error) = written {
            tracing::warn!(%error, "when a cache was last used was not written");
        }
    }

    /// The opened cache in the folder `path`, taken out of its server's caches if nothing
    /// holds it and it was not used after `seen`: for its eviction.
    ///
    /// A cache is reached only through its server's caches, under their lock, or through
    /// a hold on it that a call already has: so a cache that neither the caches' entry nor
    /// the cache itself has another hold on is held by no call, and none can take a hold
    /// on it while the lock is held.
    pub(crate) fn take_idle(&self, path: &Path, seen: u64) -> Taken<E> {
        let Some(server) = path.parent() else {
            return Taken::Closed;
        };
        for origin in self.opened_all() {
            if cache_dir(&self.dir, &origin.name) != server {
                continue;
            }
            let mut caches = origin.caches.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(repo) = caches
                .keys()
                .find(|repo| repo_cache_dir(&self.dir, &origin.name, repo) == path)
                .cloned()
            else {
                return Taken::Closed;
            };
            let idle = caches.get(&repo).is_some_and(|cell| {
                Arc::strong_count(cell) == 1
                    && cell.get().is_some_and(|cache| {
                        Arc::strong_count(cache) == 1 && cache.used.load(Ordering::Relaxed) <= seen
                    })
            });
            if !idle {
                return Taken::Busy;
            }
            return match caches
                .remove(&repo)
                .and_then(Arc::into_inner)
                .and_then(OnceCell::into_inner)
            {
                Some(cache) => Taken::Idle(cache),
                None => Taken::Busy,
            };
        }
        Taken::Closed
    }

    /// The server of `origin`, opened if it was not: one opening at a time.
    pub(crate) async fn open(&self, origin: &str) -> Result<Arc<Origin<E>>, String> {
        let cell = {
            let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(open.entry(origin.to_owned()).or_default())
        };
        cell.get_or_try_init(|| async {
            Origin::open(&self.env, &self.dir, origin, &self.stopping, &self.room)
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

    /// Closes every cache, durably, once it saved when each was last used; the first
    /// failure.
    pub(crate) async fn close(&self) -> io::Result<()> {
        self.stopping.close();
        self.save_used().await;
        let mut first = Ok(());
        for origin in self.opened_all() {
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
    /// The bound of the caches.
    room: Arc<Room>,
}

impl<E: Env> Origin<E> {
    /// The server of `origin`, whose caches are in the daemon's folder `dir`.
    fn open(
        env: &E,
        dir: &Path,
        origin: &str,
        stopping: &Arc<Semaphore>,
        room: &Arc<Room>,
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
            room: Arc::clone(room),
        }))
    }

    /// The cache of the repository `repo`, opened, or made, if it was not: one opening at
    /// a time. It is used now, for the order of evictions; the caller holds it while it
    /// uses it, which keeps it from being evicted.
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
        let cache = cell
            .get_or_try_init(|| RepoCache::open(self, repo))
            .await
            .cloned()
            .map_err(connectrpc::ConnectError::unavailable)?;
        drop(cell);
        cache
            .used
            .fetch_max(room::millis(self.env.now()), Ordering::Relaxed);
        Ok(cache)
    }

    /// The cache of the repository `repo`, if it was opened.
    pub(crate) fn opened(&self, repo: &str) -> Option<Arc<RepoCache<E>>> {
        let caches = self.caches.lock().unwrap_or_else(PoisonError::into_inner);
        caches.get(repo)?.get().cloned()
    }

    /// The caches of its repositories that are open.
    fn opened_caches(&self) -> Vec<Arc<RepoCache<E>>> {
        let caches = self.caches.lock().unwrap_or_else(PoisonError::into_inner);
        caches
            .values()
            .filter_map(|cell| cell.get().cloned())
            .collect()
    }

    /// Closes the caches of its repositories, durably; the first failure.
    async fn close(&self) -> io::Result<()> {
        let mut first = Ok(());
        for cache in self.opened_caches() {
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

    /// The client of the repository `repo`, as [`client`](Self::client) gives it, making
    /// each call in the workspace `workspace` if one is given: a caller's, passed on.
    pub(crate) fn client_in(
        &self,
        repo: &str,
        token: Option<&urd_auth::Token>,
        workspace: Option<&WorkspaceName>,
    ) -> Result<RemoteClient, connectrpc::ConnectError> {
        let client = self.client(repo, token)?;
        Ok(match workspace {
            Some(name) => client.in_workspace(name),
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
    /// Its folder.
    path: PathBuf,
    /// When it was last used, in milliseconds since the Unix epoch.
    used: AtomicU64,
    /// When it was last used, as its folder last said.
    saved: AtomicU64,
    /// The bound of the caches, told of each write.
    room: Arc<Room>,
    /// Closed at its eviction: its barriers end.
    evicted: Arc<Semaphore>,
    /// The task of its barriers.
    barriers: Mutex<Option<JoinHandle<()>>>,
}

impl<E: Env> RepoCache<E> {
    /// The cache of the repository `repo` of the server `origin`, opened, or made: no
    /// cache is evicted meanwhile.
    async fn open(origin: &Origin<E>, repo: &str) -> Result<Arc<Self>, String> {
        let path = repo_cache_dir(&origin.dir, &origin.name, repo);
        let opening = origin.room.openings.lock().await;
        let opened = open_cache(&origin.env, &path).await;
        drop(opening);
        let (cache, used) = opened.map_err(|error| {
            format!(
                "the cache of {repo} of {} does not open: {error}",
                origin.name
            )
        })?;
        let dirty = Arc::new(AtomicBool::new(false));
        let evicted = Arc::new(Semaphore::new(0));
        let barriers = tokio::spawn(barriers(
            cache.clone(),
            Arc::clone(&dirty),
            [Arc::clone(&origin.stopping), Arc::clone(&evicted)],
        ));
        let used = used.unwrap_or(0);
        Ok(Arc::new(Self {
            origin: origin.name.clone(),
            repo: repo.to_owned(),
            cache,
            flights: Flights::default(),
            expansions: Expansions::default(),
            dirty,
            path,
            used: AtomicU64::new(used),
            saved: AtomicU64::new(used),
            room: Arc::clone(&origin.room),
            evicted,
            barriers: Mutex::new(Some(barriers)),
        }))
    }

    /// Notes that the cache took a write, for the next barrier and the next pass.
    pub(crate) fn wrote(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.room.wrote.notify_one();
    }

    /// Ends its barriers, and closes it, for its eviction: what it holds need not be
    /// durable, but its files must be closed before its folder moves. A failure is logged.
    pub(crate) async fn shut(self: Arc<Self>) {
        self.evicted.close();
        let barriers = self
            .barriers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(barriers) = barriers {
            let _ = barriers.await;
        }
        if let Err(error) = self.cache.close().await {
            tracing::warn!(origin = %self.origin, repo = %self.repo, %error, "an evicted cache failed to close");
        }
    }

    /// Keeps the object `id`, of type `ty`, whose bytes are `bytes` and which came in
    /// `frame`, checked, in the namespace `ns`: whether it was kept. A failure is logged,
    /// and leaves the cache without it.
    pub(crate) async fn keep(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Vec<u8>,
    ) -> bool {
        let kept = self.cache.put_frame_in(ns, ty, id, bytes, frame).await;
        self.wrote();
        if let Err(error) = &kept {
            tracing::warn!(origin = %self.origin, repo = %self.repo, %id, %error, "the cache did not keep an object");
        }
        kept.is_ok()
    }

    /// Whether the cache holds `id` in the public namespace.
    pub(crate) async fn holds(&self, id: Hash) -> bool {
        self.cache.has(id).await.unwrap_or(false)
    }
}

/// The cache in `path`, opened, or made if it was not, in a folder its owner alone reads,
/// in the folder of its server, which its owner alone reads too; when it was last used, as
/// its folder says.
async fn open_cache<E: Env>(env: &E, path: &Path) -> Result<(Local<E>, Option<u64>), OpenError> {
    let options = || urd_local::Options::default().with_defer(true);
    let failed = |error| OpenError::Io {
        path: path.to_path_buf(),
        error: Arc::new(error),
    };
    let cache = match Local::open(env.clone(), path, options()).await {
        Ok(cache) => cache,
        Err(OpenError::NotARepository { .. }) => {
            let (fs, at) = (env.fs().clone(), path.to_path_buf());
            env.blocking(move || made_private(&fs, &at))
                .await
                .map_err(failed)?;
            match Local::init(env.clone(), path, options()).await {
                Err(OpenError::Exists { .. }) => Local::open(env.clone(), path, options()).await?,
                made => made?,
            }
        }
        Err(error) => return Err(error),
    };
    let (fs, at) = (env.fs().clone(), path.to_path_buf());
    let used = env.blocking(move || room::read_used(&fs, &at)).await;
    Ok((cache, used))
}

/// Makes the folder `dir` if it is missing, and its parent, each its owner's alone.
fn made_private<F: Fs>(fs: &F, dir: &Path) -> io::Result<()> {
    fs.create_dir_all(dir)?;
    if let Some(parent) = dir.parent() {
        fs.make_dir_private(parent)?;
    }
    fs.make_dir_private(dir)
}

/// Makes what `cache` took durable every [`BARRIER_EVERY`], if it took anything, until one
/// of `stops` is closed: the daemon's stop, or the cache's eviction.
async fn barriers<E: Env>(cache: Local<E>, dirty: Arc<AtomicBool>, stops: [Arc<Semaphore>; 2]) {
    let [stopping, evicted] = stops;
    loop {
        tokio::select! {
            biased;
            _ = stopping.acquire() => return,
            _ = evicted.acquire() => return,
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

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;
    use urd_env::sim::{SimBuilder, SimEnv};

    use super::*;

    /// Runs `test` as the one client of a simulation: on a disk and a clock of its own.
    fn simulated<Fut>(test: impl FnOnce(SimEnv) -> Fut)
    where
        Fut: Future<Output = io::Result<()>> + 'static,
    {
        let mut sim = SimBuilder::new(3).build();
        sim.client("node", test).unwrap();
        sim.run().unwrap();
    }

    /// The server of the tests: never called.
    const SERVER: &str = "http://server:1";

    #[test]
    fn when_each_opened_cache_was_used_is_given_and_written_once_it_changed() {
        simulated(|env| async move {
            let origins = Origins::new(env.clone(), Path::new("/node"), u64::MAX);
            assert!(origins.used().is_empty());
            let origin = origins.open(SERVER).await.unwrap();
            let cache = origin.cache("mono").await.unwrap();
            let used = cache.used.load(Ordering::Relaxed);
            assert!(used > 0);
            assert_eq!(origins.used(), BTreeMap::from([(cache.path.clone(), used)]));
            assert_eq!(room::read_used(env.fs(), &cache.path), None);
            origins.save_used().await;
            assert_eq!(room::read_used(env.fs(), &cache.path), Some(used));
            cache.used.store(used + 7, Ordering::Relaxed);
            origins.save_used().await;
            assert_eq!(room::read_used(env.fs(), &cache.path), Some(used + 7));
            drop((cache, origin));
            origins.stop_watches();
            origins.close().await
        });
    }

    #[test]
    fn a_cache_is_taken_for_its_eviction_only_if_nothing_holds_it_and_it_was_not_used_since() {
        simulated(|env| async move {
            let dir = Path::new("/node");
            let origins = Origins::new(env.clone(), dir, u64::MAX);
            let origin = origins.open(SERVER).await.unwrap();
            let other = origins.open("http://other:1").await.unwrap();
            let cache = origin.cache("mono").await.unwrap();
            // Another cache of its server, and one of its name on another server.
            let beside = origin.cache("beside").await.unwrap();
            let elsewhere = other.cache("mono").await.unwrap();
            let (path, used) = (cache.path.clone(), cache.used.load(Ordering::Relaxed));
            assert!(
                matches!(origins.take_idle(&path, used), Taken::Busy),
                "held by a call"
            );
            drop(cache);
            assert!(
                matches!(origins.take_idle(&path, used - 1), Taken::Busy),
                "used after the pass measured it"
            );
            assert!(matches!(
                origins.take_idle(&dir.join("nowhere"), used),
                Taken::Closed
            ));
            assert!(matches!(
                origins.take_idle(&path.with_file_name("unknown"), used),
                Taken::Closed
            ));
            match origins.take_idle(&path, used) {
                Taken::Idle(cache) => {
                    assert_eq!(cache.path, path);
                    cache.shut().await;
                }
                Taken::Busy | Taken::Closed => panic!("an idle cache is taken"),
            }
            assert!(origin.opened("mono").is_none());
            assert!(origin.opened("beside").is_some() && other.opened("mono").is_some());
            drop((beside, elsewhere, origin, other));
            origins.stop_watches();
            origins.close().await
        });
    }

    #[test]
    fn a_cache_makes_its_writes_durable_until_it_is_shut_for_its_eviction() {
        simulated(|env| async move {
            let origins = Origins::new(env.clone(), Path::new("/node"), u64::MAX);
            let origin = origins.open(SERVER).await.unwrap();
            let cache = origin.cache("mono").await.unwrap();
            let woken = || origins.room.wrote.notified().now_or_never().is_some();
            let _ = woken();
            cache.wrote();
            assert!(cache.dirty.load(Ordering::Relaxed));
            assert!(woken(), "a pass follows a write");
            tokio::time::sleep(BARRIER_EVERY * 2).await;
            assert!(
                !cache.dirty.load(Ordering::Relaxed),
                "a barrier made the write durable"
            );
            Arc::clone(&cache).shut().await;
            assert!(cache.evicted.is_closed());
            let barriers = cache
                .barriers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            assert!(barriers.is_none(), "its barriers ended");
            drop((cache, origin));
            origins.stop_watches();
            origins.close().await
        });
    }
}
