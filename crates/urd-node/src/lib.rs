//! The daemon of a machine, `urd node`: one cache of objects for all the checkouts and
//! agents of its user, fetches in flight joined, and the refs of the repositories it serves
//! kept as the server pushes their moves.
//!
//! # What it serves
//!
//! A client calls the daemon as it would call the server, with the same token, on the
//! loopback, and names the server it stands in for in a header ([`UPSTREAM_HEADER`]). The
//! daemon answers:
//!
//! - the **service of objects** (`Get`, `Expand`, `Has`, `Put`): from its cache what it
//!   holds, from the server what it lacks, which it keeps. Each object is fetched upstream
//!   at most once at a time, however many calls ask for it: a call that asks for an object
//!   already in flight waits for that flight. `Has` and `Put` go to the server. It keeps
//!   what it holds of each repository apart, in a cache of its own, and each object in its
//!   namespace (the public one, or a region's), as the server does.
//! - the **immutable reads** of a repository — changesets, the root tree of a changeset,
//!   contents — from its cache too, checked as the objects are.
//! - **refs** from memory: for each repository it serves, it holds a watch of its refs
//!   open on the server (`urd.watch.v1.Watch`), which gives their heads, then every move. A
//!   ref read is answered from there while the watch is current; a write goes to the
//!   server, whose compare-and-swap is the judge, so a read a moment late can make a write
//!   fail, never go wrong.
//! - every other call of a repository, sent on to the server with the caller's token.
//!
//! # Who it serves
//!
//! Its user alone: a call must carry the daemon's secret ([`SECRET_HEADER`]), which only
//! that user can read ([`DAEMON_FILE`]); any other is refused before anything is read. And what
//! the daemon holds goes only to a token the server accepted for the repository asked for,
//! lately ([`NodeOptions::with_trust`]): to any other, the daemon asks the server first,
//! with one `Has`.
//!
//! # What it trusts
//!
//! Nothing from upstream unchecked: every frame is checked, as the client checks it (it
//! decodes, it was asked for, its bytes hash to its id, its type is the one named), before it
//! enters the cache; what fails a check is refused, and never kept nor served. Its cache can
//! be deleted at any time while it is stopped: it fills it again.
//!
//! # What it keeps
//!
//! Its caches take at most a bound on the disk ([`NodeOptions::with_cache_limit`],
//! [`DEFAULT_CACHE_LIMIT`] by default), with the files its virtual working copies read:
//! past it, it evicts whole caches of repositories and files read, the one used least
//! lately first, never a cache under a call (see [`USED_FILE`] and [`TRASH_PREFIX`] for
//! what that leaves in their folders), nor a file read that is open or was read a moment
//! ago. The changes of a working copy are never evicted: they are its own, kept in its
//! folder, not in the caches.
//!
//! # Its folder
//!
//! | Name | What it is |
//! |---|---|
//! | [`LOCK_FILE`] | held alone by the daemon while it runs: empty, never removed |
//! | [`DAEMON_FILE`] | the port it listens on and its secret, readable by its owner alone |
//! | [`CACHE_DIR`] | a folder per server ([`cache_dir`]), and in it a cache per repository ([`repo_cache_dir`]) |
//! | [`FILES_DIR`] | the files virtual working copies read, on Linux: a folder per repository read with the same regions |
//! | [`REDIRECTIONS_DIR`] | the folders of the paths virtual working copies redirect, on Linux: a folder per working copy, by its id, never evicted ([`redirected_bytes`]) |
//! | `resolutions` | the resolutions of conflicts learned from the commits of virtual working copies, on Linux: a folder per repository read with the same regions, each bounded |
//!
//! The folder, the folder of caches, and the folder of each server and of each cache in it
//! are its owner's alone (mode `0700`) on the systems that have owners of files: the daemon
//! makes them so when it makes them, and when it opens a folder an older daemon left. On
//! Windows they keep the permissions of the folder they are in, the user's own local
//! application data, that other users don't read.
//!
//! A daemon of an older version kept a single cache per server, directly in the server's
//! folder, which nothing reads any more: it is removed when the daemon opens its folder,
//! and the caches of repositories beside it are kept.
//!
//! The folder is the user's own, in the folder of caches of the system
//! ([`default_folder`]). A client finds the daemon by its lock first ([`find`]): a lock it
//! can take is one no daemon holds, whatever file a daemon that died left, so a client never
//! waits on a dead daemon's port.

#[cfg(target_os = "linux")]
mod backend;
pub mod commands;
pub mod conflicts;
mod control;
mod flight;
mod gate;
#[cfg(target_os = "linux")]
pub mod helper;
#[cfg(target_os = "linux")]
pub mod mount;
#[cfg(target_os = "linux")]
pub mod nfs;
mod objects;
mod origin;
mod place;
mod refs;
mod repo;
mod room;
mod trust;
#[cfg(target_os = "linux")]
pub mod workspace;

use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use http::HeaderValue;
use urd_auth::Token;
use urd_engine::{Ref, RefName};
use urd_env::{Env, Fs, Listener, LockKind, LockOf};
use urd_rpc::{InvalidUrl, RemoteClient, ServiceOptions};
use urd_types::Hash;

pub use control::{CONTROL_PATH, Control, control};
pub use place::{
    CACHE_DIR, DAEMON_DRAFT, DAEMON_FILE, DAEMON_MARK, FILES_DIR, Found, LOCK_FILE, Place,
    REDIRECTIONS_DIR, REDIRECTIONS_TRASH, SECRET_HEADER, Secret, UPSTREAM_HEADER, cache_dir,
    default_folder, find, repo_cache_dir,
};
pub use room::{TRASH_PREFIX, USED_FILE, Usage, redirected_bytes, usage};

use crate::origin::Origins;

/// How long a token the server accepted for a repository is trusted for it, by default.
pub const DEFAULT_TRUST: Duration = Duration::from_mins(5);

/// How many bytes the caches of a daemon take on the disk at most, by default: 10 GiB.
pub const DEFAULT_CACHE_LIMIT: u64 = 10 << 30;

/// How a daemon serves.
#[derive(Clone, Debug)]
pub struct NodeOptions {
    trust: Duration,
    cache_limit: u64,
    mounts: bool,
    mounts_after_a_call: bool,
    tokens_file: Option<PathBuf>,
    token: Option<Token>,
    helper: bool,
    passthrough_min: Option<u64>,
    syntax_worker: Option<PathBuf>,
}

impl Default for NodeOptions {
    fn default() -> Self {
        Self {
            trust: DEFAULT_TRUST,
            cache_limit: DEFAULT_CACHE_LIMIT,
            mounts: false,
            mounts_after_a_call: false,
            tokens_file: None,
            token: None,
            helper: true,
            passthrough_min: None,
            syntax_worker: None,
        }
    }
}

impl NodeOptions {
    /// The same options, a token the server accepted for a repository trusted for it for
    /// `trust` after: [`DEFAULT_TRUST`] by default.
    #[must_use]
    pub fn with_trust(mut self, trust: Duration) -> Self {
        self.trust = trust;
        self
    }

    /// How long a token the server accepted for a repository is trusted for it.
    pub fn trust(&self) -> Duration {
        self.trust
    }

    /// The same options, the caches bounded by `limit` bytes on the disk:
    /// [`DEFAULT_CACHE_LIMIT`] by default, the files virtual working copies read counted.
    /// Past it, the daemon evicts what was used least lately: caches of repositories,
    /// whole, once no call uses them, and files read that are not open.
    #[must_use]
    pub fn with_cache_limit(mut self, limit: u64) -> Self {
        self.cache_limit = limit;
        self
    }

    /// How many bytes the caches take on the disk at most.
    pub fn cache_limit(&self) -> u64 {
        self.cache_limit
    }

    /// The same options, the daemon serving virtual working copies if `mounts`: on Linux,
    /// it mounts those it keeps when it starts, mounts new ones when asked
    /// ([`Control::mount`]), and unmounts them when it stops. Off by default, and on other
    /// systems.
    #[must_use]
    pub fn with_mounts(mut self, mounts: bool) -> Self {
        self.mounts = mounts;
        self
    }

    /// Whether the daemon serves virtual working copies.
    pub fn mounts(&self) -> bool {
        self.mounts
    }

    /// The same options, the working copies the daemon keeps mounted at its start only once
    /// a call waits for them, if `after`: so that a check can run a command in one while
    /// the daemon serves and has not mounted it again yet, as for a moment after each start.
    /// Off by default.
    #[must_use]
    pub fn with_mounts_after_a_call(mut self, after: bool) -> Self {
        self.mounts_after_a_call = after;
        self
    }

    /// The same options, the virtual working copies fetching with the token their user
    /// keeps for each server in the file `file` (see [`urd_auth::kept`]), as it is when they
    /// fetch: read again a moment later at most, so that a token kept or forgotten there
    /// is the one they send next. None by default.
    #[must_use]
    pub fn with_tokens_file(mut self, file: PathBuf) -> Self {
        self.tokens_file = Some(file);
        self
    }

    /// The file of tokens the virtual working copies fetch with, if they read one.
    pub fn tokens_file(&self) -> Option<&Path> {
        self.tokens_file.as_deref()
    }

    /// The same options, the virtual working copies fetching from every server with
    /// `token`, whatever the file of tokens keeps: as a command run with `URD_TOKEN` does.
    #[must_use]
    pub fn with_token(mut self, token: Token) -> Self {
        self.token = Some(token);
        self
    }

    /// The same options, the working copies mounted through Urd's privileged helper when
    /// one answers if `helper` (on by default), else always as this user can, without it.
    #[must_use]
    pub fn with_helper(mut self, helper: bool) -> Self {
        self.helper = helper;
        self
    }

    /// The same options, the opens to read of files at least `min` bytes long passed
    /// through to the files that hold their content, on the mounts the helper made:
    /// 64 KiB by default; `u64::MAX` passes none through.
    #[must_use]
    pub fn with_passthrough_min(mut self, min: u64) -> Self {
        self.passthrough_min = Some(min);
        self
    }

    /// The same options, the merges of moves parsing by syntax trees in workers that run
    /// `program` with the worker's argument (see [`run_syntax_worker_if_asked`]). By
    /// default the running program, whose `main` calls it first thing.
    #[must_use]
    pub fn with_syntax_worker(mut self, program: PathBuf) -> Self {
        self.syntax_worker = Some(program);
        self
    }
}

/// Makes this process a worker of the merge by syntax trees, and never returns, if its
/// arguments say so; else returns at once. A program that runs a daemon calls it first
/// thing in `main`, before it starts a runtime or a thread: the merges of the moves of the
/// virtual working copies parse the files they merge in workers of the program itself,
/// sandboxed processes that can do nothing but compute. Elsewhere than Linux, it returns.
pub fn run_syntax_worker_if_asked() {
    #[cfg(target_os = "linux")]
    urd_syntax::sandbox::run_worker_if_asked();
}

/// Why a daemon could not start or serve.
#[derive(Debug)]
#[non_exhaustive]
pub enum NodeError {
    /// Another daemon serves the folder.
    Running {
        /// The folder.
        dir: PathBuf,
    },
    /// The disk, or the environment's randomness, failed.
    Io {
        /// What the daemon was doing.
        what: String,
        /// The error.
        error: io::Error,
    },
}

impl fmt::Display for NodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Running { dir } => {
                write!(f, "a daemon already serves {}", dir.display())
            }
            Self::Io { what, error } => write!(f, "{what}: {error}"),
        }
    }
}

impl std::error::Error for NodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Running { .. } => None,
            Self::Io { error, .. } => Some(error),
        }
    }
}

/// The error of `what`, which failed with `error`.
fn io_error(what: impl Into<String>) -> impl FnOnce(io::Error) -> NodeError {
    let what = what.into();
    move |error| NodeError::Io { what, error }
}

/// What a daemon shares between its calls.
pub(crate) struct Shared<E: Env> {
    pub(crate) env: E,
    pub(crate) secret: Secret,
    pub(crate) trust: trust::Trust,
    pub(crate) origins: Origins<E>,
}

/// A daemon, which holds its folder: [`run`](Self::run) serves it.
pub struct Node<E: Env> {
    dir: PathBuf,
    shared: Arc<Shared<E>>,
    lock: LockOf<E>,
    /// Its virtual working copies, if it serves them.
    #[cfg(target_os = "linux")]
    workspaces: Option<Arc<workspace::Workspaces<E>>>,
}

impl<E: Env> fmt::Debug for Node<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Node")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl<E: Env> Node<E> {
    /// The daemon of the folder `dir`, made if missing: it holds the folder's lock from now
    /// until it is dropped, and has a new secret. Nothing is served before
    /// [`run`](Self::run). The folder and its folders of caches are made its owner's alone,
    /// and what an eviction a crash cut short left is removed.
    ///
    /// # Errors
    ///
    /// [`NodeError::Running`] if another daemon holds the folder; [`NodeError::Io`] if the
    /// disk fails, or a folder can't be made private.
    pub async fn open(env: E, dir: &Path, options: NodeOptions) -> Result<Self, NodeError> {
        let (fs, at) = (env.fs().clone(), dir.to_path_buf());
        env.blocking(move || {
            let cache = at.join(CACHE_DIR);
            fs.create_dir_all(&cache)?;
            fs.make_dir_private(&at)?;
            fs.make_dir_private(&cache)
        })
        .await
        .map_err(io_error(format!(
            "making {} its owner's alone",
            dir.display()
        )))?;
        let (fs, at) = (env.fs().clone(), dir.to_path_buf());
        let lock = env
            .blocking(move || {
                let cache = at.join(CACHE_DIR);
                let lock = fs.try_lock(&at.join(LOCK_FILE), LockKind::Exclusive)?;
                if lock.is_some() {
                    // A daemon that died left its file, which names a port nothing serves: once
                    // the lock is held, a client would read it as this daemon's until the new
                    // one is written. It goes first.
                    match fs.remove_file(&at.join(DAEMON_FILE)) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                    if let Err(error) = place::remove_old_caches(&fs, &cache) {
                        tracing::warn!(%error, "a cache of an older daemon was not removed");
                    }
                    place::tidy(&fs, &cache).map_err(|error| {
                        io::Error::new(
                            error.kind(),
                            format!("making the caches their owner's alone: {error}"),
                        )
                    })?;
                }
                Ok(lock)
            })
            .await
            .map_err(io_error(format!("taking the lock of {}", dir.display())))?;
        let Some(lock) = lock else {
            return Err(NodeError::Running {
                dir: dir.to_path_buf(),
            });
        };
        let secret = Secret::generate(&env).map_err(io_error("making a secret"))?;
        let shared = Arc::new(Shared {
            origins: Origins::new(env.clone(), dir, options.cache_limit),
            env,
            secret,
            trust: trust::Trust::new(options.trust),
        });
        #[cfg(target_os = "linux")]
        let workspaces = options.mounts.then(|| {
            let tokens =
                workspace::UserTokens::new(shared.env.clone(), options.tokens_file, options.token);
            let workspaces = workspace::Workspaces::new(Arc::clone(&shared), dir, tokens);
            Arc::new(
                workspaces
                    .mounting_after_a_call(options.mounts_after_a_call)
                    .mounting_with(workspace::MountSettings {
                        helper: options.helper,
                        passthrough_min: options.passthrough_min,
                    })
                    .merging_by_syntax(options.syntax_worker),
            )
        });
        #[cfg(not(target_os = "linux"))]
        let _ = (
            options.mounts,
            options.mounts_after_a_call,
            options.tokens_file,
            options.token,
            options.helper,
            options.passthrough_min,
            options.syntax_worker,
        );
        Ok(Self {
            dir: dir.to_path_buf(),
            shared,
            lock,
            #[cfg(target_os = "linux")]
            workspaces,
        })
    }

    /// What the daemon holds, as it serves: for a check, or a diagnosis.
    pub fn view(&self) -> NodeView<E> {
        NodeView {
            shared: Arc::clone(&self.shared),
            #[cfg(target_os = "linux")]
            workspaces: self.workspaces.clone(),
        }
    }

    /// Serves on `listener`, on the loopback, until `stop` resolves: writes where it listens
    /// and its secret in its folder's [`DAEMON_FILE`] first, which it removes once stopped.
    /// Keeps its caches under their bound meanwhile. At its stop, it ends its watches, lets
    /// the calls under way end, and closes its caches.
    ///
    /// # Errors
    ///
    /// [`NodeError::Io`] if the disk fails to write or remove its file, or a cache fails to
    /// close.
    pub async fn run<L: Listener>(
        self,
        listener: L,
        stop: impl Future<Output = ()> + Send,
    ) -> Result<(), NodeError> {
        let port = listener
            .local_port()
            .map_err(io_error("reading the port it listens on"))?;
        let found = Found {
            port,
            secret: self.shared.secret.clone(),
            limit: Some(self.shared.origins.room.limit),
        };
        place::write(&self.shared.env, &self.dir, &found)
            .await
            .map_err(io_error(format!(
                "writing {}",
                self.dir.join(DAEMON_FILE).display()
            )))?;
        tracing::info!(port, dir = %self.dir.display(), "the daemon serves");
        let janitor = tokio::spawn(room::janitor(Arc::clone(&self.shared)));
        let options = ServiceOptions::default().with_interceptor(Arc::new(gate::Gate {
            shared: Arc::clone(&self.shared),
        }));
        let repos = urd_rpc::router_with_objects(
            repo::NodeResolver {
                shared: Arc::clone(&self.shared),
            },
            Arc::new(objects::NodeObjects {
                shared: Arc::clone(&self.shared),
            }),
            &options,
        );
        #[cfg(target_os = "linux")]
        let (router, ticker) = match &self.workspaces {
            Some(workspaces) => {
                // Mounted as the daemon serves: a server upstream that doesn't answer
                // delays the calls of working copies alone.
                let ticker = tokio::spawn(workspace::ticker(
                    Arc::clone(workspaces),
                    Arc::clone(&self.shared.origins.stopping),
                ));
                (
                    control_router(&self.shared, workspaces, repos),
                    Some(ticker),
                )
            }
            None => (repos, None),
        };
        #[cfg(not(target_os = "linux"))]
        let router = repos;
        let origins = &self.shared.origins;
        urd_rpc::serve(listener, router, async move {
            stop.await;
            // A watch lasts until it is ended: the clients' calls end on their own.
            origins.stop_watches();
        })
        .await;
        // No eviction runs as the caches close.
        let _ = janitor.await;
        #[cfg(target_os = "linux")]
        if let Some(workspaces) = &self.workspaces {
            if let Some(ticker) = ticker {
                let _ = ticker.await;
            }
            workspaces.stop().await;
        }
        let removed = place::remove(&self.shared.env, &self.dir).await;
        let closed = self.shared.origins.close().await;
        drop(self.lock);
        tracing::info!(dir = %self.dir.display(), "the daemon stopped");
        removed.map_err(io_error(format!(
            "removing {}",
            self.dir.join(DAEMON_FILE).display()
        )))?;
        closed.map_err(io_error("closing the caches"))
    }
}

/// The router of the daemon: its own service at [`CONTROL_PATH`], the repositories' at
/// every other path.
#[cfg(target_os = "linux")]
fn control_router<E: Env>(
    shared: &Arc<Shared<E>>,
    workspaces: &Arc<workspace::Workspaces<E>>,
    repos: axum::Router,
) -> axum::Router {
    let service = connectrpc::ConnectRpcService::new(
        urd_proto::node::v1::WorkspacesServer::from_arc(Arc::new(workspace::WorkspaceService {
            workspaces: Arc::clone(workspaces),
        })),
    )
    .with_interceptor_arc(Arc::new(control::SecretGate {
        secret: shared.secret.clone(),
    }));
    axum::Router::new()
        .nest_service(&format!("/{CONTROL_PATH}"), service)
        .fallback_service(repos)
}

/// What a daemon holds, read as it serves.
pub struct NodeView<E: Env> {
    shared: Arc<Shared<E>>,
    #[cfg(target_os = "linux")]
    workspaces: Option<Arc<workspace::Workspaces<E>>>,
}

impl<E: Env> Clone for NodeView<E> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            #[cfg(target_os = "linux")]
            workspaces: self.workspaces.clone(),
        }
    }
}

impl<E: Env> fmt::Debug for NodeView<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("NodeView")
    }
}

impl<E: Env> NodeView<E> {
    /// What the caches took on the disk when the daemon last measured them: at its start,
    /// then a moment after each write.
    pub fn usage(&self) -> Usage {
        self.shared.origins.room.usage()
    }

    /// How many bytes the caches take on the disk at most.
    pub fn cache_limit(&self) -> u64 {
        self.shared.origins.room.limit
    }

    /// What the base of the working copy `id` was asked, and fetched upstream, if the
    /// daemon serves it mounted.
    #[cfg(target_os = "linux")]
    pub async fn workspace_stats(&self, id: &str) -> Option<Arc<workspace::SourceStats>> {
        self.workspaces.as_ref()?.stats(id).await
    }

    /// The refs of the repository `repo` of the server of `origin`, as the daemon keeps
    /// them, if its watch of them is current.
    pub fn refs(&self, origin: &str, repo: &str) -> Option<Vec<(RefName, Ref)>> {
        self.shared.origins.opened(origin)?.refs.current(repo)
    }

    /// Whether the daemon's cache of the repository `repo` of the server of `origin` holds
    /// the object `id`, in the public namespace.
    pub async fn holds(&self, origin: &str, repo: &str, id: Hash) -> bool {
        match self
            .shared
            .origins
            .opened(origin)
            .and_then(|origin| origin.opened(repo))
        {
            Some(cache) => cache.holds(id).await,
            None => false,
        }
    }
}

/// A client of the repository at `upstream`, a URL such as `https://host/mono`, through the
/// daemon `found`: its calls go to the daemon on the loopback, with its secret, and name
/// the server of `upstream` as the one the daemon stands in for. A token is the caller's
/// to add ([`RemoteClient::with_token`]), as it is the server's.
///
/// # Errors
///
/// [`InvalidUrl`] if `upstream` is not an `http` or `https` URL with a host and a
/// repository's name.
pub fn client<E: Env>(env: &E, found: &Found, upstream: &str) -> Result<RemoteClient, InvalidUrl> {
    let (origin, repo) = gate::split_url(upstream).ok_or_else(|| InvalidUrl {
        url: upstream.to_owned(),
        why: "not a repository of a server",
    })?;
    let local = RemoteClient::new(env, &format!("http://127.0.0.1:{}/{repo}", found.port))?;
    let invalid = || InvalidUrl {
        url: upstream.to_owned(),
        why: "not a URL a header carries",
    };
    let mut secret =
        HeaderValue::try_from(found.secret.as_str().to_owned()).map_err(|_| invalid())?;
    secret.set_sensitive(true);
    let origin = HeaderValue::try_from(origin).map_err(|_| invalid())?;
    Ok(local.with_headers(move |headers| {
        headers.insert(SECRET_HEADER, secret.clone());
        headers.insert(UPSTREAM_HEADER, origin.clone());
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_options_of_a_daemon_keep_what_each_sets_and_nothing_else() {
        let token: Token = "own".parse().unwrap();
        let file = PathBuf::from("/home/ada/.config/urd/tokens.toml");
        let default = NodeOptions::default();
        assert!(!default.mounts());
        assert_eq!(default.tokens_file(), None);
        let set = NodeOptions::default()
            .with_mounts(true)
            .with_cache_limit(1 << 20)
            .with_tokens_file(file.clone())
            .with_token(token.clone());
        assert!(set.mounts());
        assert_eq!(set.cache_limit(), 1 << 20);
        assert_eq!(set.tokens_file(), Some(file.as_path()));
        assert_eq!(set.token, Some(token));
        assert_eq!(set.trust(), DEFAULT_TRUST);
    }
}
