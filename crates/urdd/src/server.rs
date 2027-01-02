//! The server: a data folder's repositories on one listener, its admin service on another,
//! until a stop.
//!
//! [`Server::open`] takes the data folder: its lock, its configuration, its certificate, its
//! key, which checks every token and signs those of sign-ins. Its registry — the records of
//! the repositories, the users and the revoked tokens — is in its directory, copied in
//! memory once the directory opened ([`copies`](crate::copies)), from which a person's
//! token gets its rights at each call.
//! [`Server::run`] serves the two listeners it is given, which come from the environment's
//! network, so the same server runs on the real network and in the simulation. Each
//! connection runs on a task of its own, its calls in parallel as the engine allows; one
//! the server closes while its client still sends lingers a moment, so that its answer is
//! not lost to a reset (see [`linger`](crate::linger)). Past the connections it serves at
//! once ([`Limits::connections`](crate::Limits::connections)), a new one waits in the
//! listening socket's queue until one ends; the log says so, and says when a connection
//! could not be accepted, at most once a minute each.
//!
//! # The stop
//!
//! What the stop does, as a client sees it, is described on [`Server`]. Inside, it keeps
//! one rule: **once [`Server::run`] returns, nothing of the server runs, and every
//! repository's store is closed, its lock free, and so is the replica of the cluster's
//! directory**, so that the process may end, or open the folder again. So it ends every
//! task that holds a repository, in this order:
//!
//! 1. **It stops accepting.** The listeners close, `GET /healthz` answers 503, the tasks of
//!    the server's own (the copies of the registry, the sweep of the trash, the writing of
//!    the repositories in the directory's map, the cluster's) are cut and waited for; a
//!    purge begun goes on, on a task of its own.
//! 2. **The watches end**, as the feeds of every repository close.
//! 3. **The calls drain, or are cut.** Each connection is asked to end once its calls are
//!    answered, and the stop waits for the connections and for every call, counted wherever
//!    it runs ([`calls`](crate::calls): hyper runs each call of HTTP/2 on a task of its own,
//!    which outlives its connection), up to the stop's time limit (`limits.stop_ms`). Past
//!    it, it cuts the connections and the calls left, and waits for them to end.
//! 4. **The repositories' openings, closings and purges end**, whole: each runs on a task of
//!    its own, which a call cut did not cut (see [`repos`](crate::repos)). None begins
//!    after.
//! 5. **Each repository's own tasks end**: its work in the background is cut at once, and
//!    goes on at the next opening; its lands and the moves of its workspaces told to its
//!    watches are waited for up to the stop's time limit, then cut.
//! 6. **Each store closes, with its last barrier**, so that what it held back is durable,
//!    and its lock is freed.
//! 7. **The replica of the cluster's directory closes**, once it opened: an opening under
//!    way, which began with the serving, ends whole first.
//! 8. **The folder is freed**, last, so that no other server takes it while a store of this
//!    one is open: the file that says where the server serves is removed, and the folder's
//!    lock freed as the server is dropped; `run` returns.
//!
//! So a stop ends within its time limit, plus the time the openings under way and the last
//! barriers take.

mod directory;
mod keeping;

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::routing::get;
use connectrpc::server::{ConnectionConfig, ConnectionInfo, serve_connection};
use http::StatusCode;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use urd_auth::{Op, RootKey, Verifier};
use urd_engine::{Engine, LandLimits, LandMerger, RepoApi, WorkspaceName};
use urd_env::{Env, Listener, LockOf};
use urd_meta::MetaBackend;
use urd_rpc::{Guard, ServiceOptions, WorkspaceFeed};
use urd_store::ObjectBackend;
use urd_types::changeset::Person;

use crate::accounts;
use crate::admin;
use crate::calls::{Calls, Tracked};
use crate::catalog;
use crate::cluster;
use crate::config::{Config, Land};
use crate::copies::{Copies, import};
use crate::durable::{Coalescer, Objects, Settle};
use crate::folder::{self, FolderError};
use crate::lander::Landers;
use crate::limits::{Admission, ConnectionSlots, Metered};
use crate::linger;
use crate::log::Logged;
use crate::login::{self, Login};
use crate::meta::Directory;
use crate::minting::{self, Minter};
use crate::registry::Registry;
use crate::repos::{Opened, Opener, Opening, Repos, Resolver};
use crate::roster::Roster;
use crate::tasks::Tasks;
use crate::tls;
use crate::tokens::Revocations;

/// How long a client may take to finish the handshake of TLS.
const HANDSHAKE: Duration = Duration::from_secs(10);

/// How long the server waits after a failure to accept a connection.
const ACCEPT_PAUSE: Duration = Duration::from_millis(50);

/// How often, at most, the log says that the connections are at their limit, or that one
/// could not be accepted.
const SAID_EVERY: Duration = Duration::from_secs(60);

/// How long the calls cut at the stop may take to end before the log says they hang.
const CUT_CALLS_END: Duration = Duration::from_secs(1);

/// How long a connection of HTTP/2 may stay quiet before the server pings it, as servers of
/// gRPC do by default: one whose client does not answer within 20 seconds is closed. It also
/// gives hyper tokio's clock, which the simulation drives: without it, hyper would time the
/// pings that size a connection's windows by the system's clock.
const KEEP_ALIVE: Duration = Duration::from_hours(2);

/// What a server is told at its start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Serve plain HTTP on an address that is not on the loopback: anyone on the network
    /// between reads and changes the repositories. Said again in the log at the start.
    pub insecure_plain: bool,
}

/// Why a server did not start, or failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum ServeError {
    /// The data folder could not be used.
    Folder(FolderError),
    /// Plain HTTP on an address that is not on the loopback, without
    /// [`Options::insecure_plain`].
    PlainNotLoopback {
        /// The address.
        listen: SocketAddr,
    },
    /// The certificate or the key of TLS could not be used.
    Tls(String),
    /// The cluster is configured, and the folder's node of it could not be read.
    Cluster(cluster::ClusterError),
    /// The server's replica of its cluster's directory could not be opened or closed.
    Directory(urd_meta::MetaError),
}

impl std::fmt::Display for ServeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Folder(error) => write!(f, "{error}"),
            Self::PlainNotLoopback { listen } => write!(
                f,
                "{listen} is not a loopback address, and no TLS is configured: give `tls` in \
                 the configuration, or --insecure-plain to serve plain HTTP to the network"
            ),
            Self::Tls(why) => write!(f, "TLS: {why}"),
            Self::Cluster(error) => write!(f, "the cluster: {error}"),
            Self::Directory(error) => write!(f, "the directory of the cluster: {error}"),
        }
    }
}

impl std::error::Error for ServeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Folder(error) => Some(error),
            Self::Cluster(error) => Some(error),
            Self::Directory(error) => Some(error),
            _ => None,
        }
    }
}

impl From<FolderError> for ServeError {
    fn from(error: FolderError) -> Self {
        Self::Folder(error)
    }
}

/// A data folder, taken to be served.
///
/// **The stop.** When the future `stop` given to [`Server::run`] resolves (the program
/// gives it SIGTERM and Ctrl-C), the server:
///
/// 1. stops accepting connections, and `GET /healthz` answers 503;
/// 2. asks each connection to end once its calls are answered: HTTP/2 sends GOAWAY, an idle
///    HTTP/1.1 connection closes;
/// 3. waits for the calls in flight up to the stop's time limit (`limits.stop_ms`), then
///    cuts those left: their clients see the connection break, or the call fail as
///    `unavailable`, and what a cut call did is what [`RepoApi`] allows of a call that
///    fails;
/// 4. closes every repository, with a last barrier, so that what it holds back is durable
///    and its locks free: nothing it started runs on, a land it began within the time limit
///    left, then cut;
/// 5. closes its replica of the cluster's directory;
/// 6. frees the data folder.
///
/// The order inside, and what it waits for, is in the documentation of the module.
pub struct Server<E: Env> {
    env: E,
    dir: PathBuf,
    config: Config,
    tls: Option<TlsAcceptor>,
    /// The DNS names of the certificate of TLS: the addresses of sign-ins when the
    /// configuration names none.
    names: Vec<String>,
    options: Options,
    /// What merges the files of the lands of every repository by syntax trees.
    syntax: Arc<Syntax>,
    /// What checks the token of each call.
    verifier: Arc<Verifier>,
    /// The copies of the registry: the rights of a person's token at each call.
    copies: Arc<Copies>,
    /// The folder's files of an older version, to import into the directory once it
    /// opened; none once imported.
    files: Option<import::Files>,
    /// The tasks that keep the copies current, once started: cut at the stop.
    keeping: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    /// The folder's key, which signs the tokens of sign-ins.
    key: Arc<RootKey>,
    /// The server's node in the group of each repository.
    node: u64,
    /// The server's node of its cluster, if it serves one.
    cluster: Option<Arc<cluster::Node<E>>>,
    /// The server's replica of its cluster's directory, once open.
    directory: Arc<Directory<E>>,
    /// The data folder's lock, held until the server is dropped.
    _lock: LockOf<E>,
}

impl<E: Env> std::fmt::Debug for Server<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("dir", &self.dir)
            .field("config", &self.config)
            .field("tls", &self.tls.is_some())
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl<E: Env> Server<E> {
    /// Takes the data folder `dir` to serve it: reads and checks its configuration, takes
    /// its lock, reads its node ([`folder::node`], drawn and written at the first start),
    /// its key, which it keeps in memory to sign the tokens of sign-ins, the certificate
    /// and key of TLS if it names them, and its node of the cluster if it serves one
    /// (`cluster.listen`). A folder of an older version has its records, its users' files
    /// and its list of revoked tokens read too, to import into its directory once it
    /// opened ([`crate::copies::import`]).
    ///
    /// # Errors
    ///
    /// [`ServeError::Folder`] if `dir` is no data folder, its configuration is not valid,
    /// its key does not read, a file to import does not read, or another holds its lock; [`ServeError::PlainNotLoopback`] if it would serve plain
    /// HTTP to the network unasked; [`ServeError::Tls`] if its certificate or key can't be
    /// used; [`ServeError::Cluster`] if it serves a cluster and its node of it does not
    /// read.
    pub async fn open(env: E, dir: &Path, options: Options) -> Result<Self, ServeError> {
        let config = folder::read_config(&env, dir).await?;
        if config.tls.is_none() && !config.listen.ip().is_loopback() && !options.insecure_plain {
            return Err(ServeError::PlainNotLoopback {
                listen: config.listen,
            });
        }
        let lock = folder::try_lock(&env, dir)
            .await?
            .ok_or_else(|| FolderError::Busy {
                lock: dir.join(folder::LOCK_FILE),
            })?;
        let key = Arc::new(folder::read_key(&env, dir).await?);
        let node = folder::node(&env, dir).await?;
        let files = import::read(&env, dir).await?;
        let registry = Arc::new(Registry::default());
        let roster = Roster::new(Arc::clone(&registry));
        let people: Arc<dyn urd_auth::People> = Arc::clone(&roster) as _;
        let verifier = Arc::new(Verifier::new(key.public()).with_people(people));
        let lease = config.cluster.copy_lease;
        let copies = Copies::new(registry, roster, Some(Arc::clone(&verifier)), node, lease);
        let (tls, names) = match &config.tls {
            Some(files) => {
                let (acceptor, names) = tls::acceptor(&env, dir, files)
                    .await
                    .map_err(ServeError::Tls)?;
                (Some(acceptor), names)
            }
            None => (None, Vec::new()),
        };
        let cluster = match config.cluster.listen {
            Some(_) => Some(Arc::new(
                cluster::Node::open(env.clone(), dir, config.cluster.cert_ttl)
                    .await
                    .map_err(ServeError::Cluster)?,
            )),
            None => None,
        };
        let syntax = Arc::new(Syntax::without(NO_WORKERS));
        let directory = cluster.as_ref().map_or_else(
            || Arc::new(Directory::new()),
            |node| Arc::clone(node.directory()),
        );
        Ok(Self {
            env,
            dir: dir.to_path_buf(),
            config,
            tls,
            names,
            options,
            syntax,
            verifier,
            copies,
            files,
            keeping: Arc::default(),
            key,
            node,
            cluster,
            directory,
            _lock: lock,
        })
    }

    /// The same server, its lands merging by syntax trees in workers that run `program`,
    /// or the running program if `None`: a program that calls
    /// [`run_worker_if_asked`](crate::syntax::run_worker_if_asked) first thing, as `urdd`
    /// does. Without it, the lands merge without the syntax step. Where the sandbox is not
    /// built, there are no workers to run, which the log says once.
    #[must_use]
    pub fn with_syntax(mut self, program: Option<PathBuf>) -> Self {
        self.syntax = Arc::new(Syntax::of_land(&self.config.land, program));
        self
    }

    /// Starts the workers of the syntax-tree merge kept ahead for lands (`land.spares`),
    /// and waits until they are ready or none can start, which the log says once: on a
    /// thread that may block, once, before the server serves.
    pub fn prepare_syntax(&self) {
        self.syntax.prepare();
    }

    /// Why the server's lands merge without the syntax-tree step, if they do: known once a
    /// worker started or failed to, or at once where the sandbox is not built.
    pub fn syntax_off(&self) -> Option<String> {
        self.syntax.off()
    }

    /// What reads the revoked tokens again from the directory, while the server runs.
    pub fn revocations(&self) -> Revocations {
        Revocations::new(Arc::clone(&self.copies), &self.dir)
    }

    /// The configuration of the data folder.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Serves the repositories on `listener`, and the admin service on `admin`, until
    /// `stop` resolves; then stops as [`Server`] says, and returns.
    /// The listeners should be bound to the addresses of the configuration: the server
    /// writes them in the data folder, with the ports the listeners have, for the commands
    /// that look for it.
    ///
    /// # Errors
    ///
    /// [`ServeError::Folder`] if the addresses can't be written in the data folder;
    /// [`ServeError::Directory`] if the server's replica of its cluster's directory can't be
    /// opened or closed: the server then stops once it opened.
    pub fn run<L, M, F>(
        self,
        listener: L,
        admin: M,
        stop: F,
    ) -> Pin<Box<impl Future<Output = Result<(), ServeError>>>>
    where
        L: Listener,
        M: Listener,
        F: Future<Output = ()> + Send,
    {
        self.run_with_cluster(listener, admin, None::<L>, stop)
    }

    /// What the server's node of its cluster is, if it serves one.
    pub fn cluster(&self) -> Option<&Arc<cluster::Node<E>>> {
        self.cluster.as_ref()
    }

    /// Serves as [`Server::run`] does, and the cluster on `cluster` if the folder serves
    /// one: its links and joins, the renewals of its node's certificate, and its list of
    /// revoked certificates read again every few seconds, until the stop.
    ///
    /// # Errors
    ///
    /// As [`Server::run`].
    pub fn run_with_cluster<L, M, C, F>(
        self,
        listener: L,
        admin: M,
        cluster: Option<C>,
        stop: F,
    ) -> Pin<Box<impl Future<Output = Result<(), ServeError>>>>
    where
        L: Listener,
        M: Listener,
        C: Listener,
        F: Future<Output = ()> + Send,
    {
        // On the heap: the server's state is large, and the futures that await its run
        // are kept small.
        Box::pin(self.serving(listener, admin, cluster, stop))
    }

    /// Serves: see [`Server::run_with_cluster`].
    async fn serving<L, M, C, F>(
        mut self,
        listener: L,
        admin: M,
        cluster: Option<C>,
        stop: F,
    ) -> Result<(), ServeError>
    where
        L: Listener,
        M: Listener,
        C: Listener,
        F: Future<Output = ()> + Send,
    {
        let (committer, land) = (self.config.committer.clone(), self.config.land.clone());
        let trash_days = self.config.bubbles.trash_days;
        // One merger for every repository: a worker serves one land, of one of them.
        let merger: Arc<dyn LandMerger> = self.syntax.clone();
        let repos = Arc::new(
            Repos::new(
                (self.env.clone(), &self.dir, self.node),
                Arc::clone(&self.copies),
                Box::new(move |env, coalescer, workspaces, tasks| {
                    open_engine(
                        env,
                        (&coalescer, workspaces, tasks),
                        committer.clone(),
                        &land,
                        Arc::clone(&merger),
                        trash_days,
                    )
                }),
                acting,
                in_workspace,
            )
            .with_open_bubbles(self.config.bubbles.open_stores)
            .with_stop_time(self.config.limits.stop_time),
        );
        // The server's replica of its cluster's directory (see [`directory`]). It opens
        // while the server starts serving: the calls that read it wait for it, and its first
        // opening syncs the disk some thirty times, which would hold back the address the
        // commands wait for. If it fails to open, or the cluster refuses the node, the
        // server stops as at `stop`, and says why.
        let announced = self.announced(cluster.as_ref());
        let stopping = Arc::new(directory::Stopping::default());
        let slot = Arc::clone(&self.directory);
        let opening = directory::opening(
            (self.env.clone(), self.dir.join(urd_ca::store::CLUSTER_DIR)),
            (self.node, self.cluster.clone(), announced.clone()),
            slot,
            Arc::clone(&stopping),
        );
        let opening = self.copying(opening, &repos, &stopping);
        let admitting = match (&self.cluster, &announced) {
            (Some(node), Some(at)) if !node.holds_authority() => Some(tokio::spawn(
                directory::admit_forever(Arc::clone(node), at.clone(), Arc::clone(&stopping)),
            )),
            _ => None,
        };
        let stop = {
            let stopping = Arc::clone(&stopping);
            async move {
                tokio::select! {
                    () = stop => {}
                    () = stopping.stopped() => {}
                }
            }
        };
        let directory = Arc::clone(&self.directory);
        let (opened, served) =
            tokio::join!(opening, self.serve(repos, (listener, admin, cluster), stop));
        // The stop's last steps, once the repositories closed: the entry into the directory
        // is cut, the directory closes, then the folder is freed, its lock as `self` is
        // dropped.
        if let Some(admitting) = admitting {
            admitting.abort();
            let _ = admitting.await;
        }
        // A start of the copies that ended after the stop took their tasks.
        let keeping = std::mem::take(&mut *lock(&self.keeping));
        for task in keeping {
            task.abort();
            let _ = task.await;
        }
        self.copies.detach("the server stopped");
        directory.gone("the server stopped");
        let closed = match opened {
            Some(meta) => meta.close().await.map_err(ServeError::Directory),
            None => Ok(()),
        };
        folder::remove_serving(&self.env, &self.dir).await;
        tracing::info!("stopped");
        match stopping.why() {
            Some(why) => Err(why),
            None => served.and(closed),
        }
    }

    /// `opening`, the opening of the replica of the directory, then the start of the copies
    /// of the registry over it ([`keeping`]): stops the server through `stopping` if they
    /// fail to start. Gives the replica opened, to close at the stop.
    fn copying<A, O>(
        &mut self,
        opening: O,
        repos: &Arc<Repos<E, A>>,
        stopping: &Arc<directory::Stopping>,
    ) -> impl Future<Output = Option<urd_raft::MetaNode<E>>> + Send + use<E, A, O>
    where
        A: RepoApi + 'static,
        O: Future<Output = Option<urd_raft::MetaNode<E>>> + Send,
    {
        let (env, dir) = (self.env.clone(), self.dir.clone());
        let (copies, cluster, files) = (
            Arc::clone(&self.copies),
            self.cluster.clone(),
            self.files.take(),
        );
        let (repos, stopping, keeping) = (
            Arc::clone(repos),
            Arc::clone(stopping),
            Arc::clone(&self.keeping),
        );
        async move {
            let meta = opening.await;
            if stopping.is_stopped() {
                return meta;
            }
            let started = keeping::start(
                (&env, &dir),
                &copies,
                (meta.as_ref(), cluster.as_ref()),
                files,
                &repos,
            )
            .await;
            match started {
                Ok(tasks) => lock(&keeping).extend(tasks),
                Err(error) => {
                    tracing::error!(target: "urdd::copies", "can't copy the registry: {error}");
                    copies.detach(error.to_string());
                    stopping.stop(error);
                }
            }
            meta
        }
    }

    /// The address the other nodes of the cluster dial this node at: its cluster's
    /// listener's, at the port `cluster` has, unless it names no one machine.
    fn announced<C: Listener>(&self, cluster: Option<&C>) -> Option<String> {
        let (Some(at), Some(listener)) = (self.config.cluster.listen, cluster) else {
            return None;
        };
        if at.ip().is_unspecified() {
            return None;
        }
        Some(address(at, listener.local_port().ok()))
    }

    /// The services of the repositories and of the admin, each with its limits and its
    /// log; their health checks answer as `accepting` says; sign-ins are taken at
    /// `addresses`.
    fn services<A: RepoApi + 'static>(
        &self,
        repos: &Arc<Repos<E, A>>,
        accepting: &Arc<AtomicBool>,
        addresses: Vec<String>,
    ) -> (Logged<Metered<axum::Router>>, Logged<Metered<axum::Router>>) {
        let limits = &self.config.limits;
        let admitting = Admission::new(limits);
        let budget = admitting.budget();
        let admission: Arc<dyn connectrpc::Interceptor> = Arc::new(admitting);
        // In this order, each before the body of a call is read: the limits bound every
        // call, the token of one that comes through is checked, and only then is its
        // repository opened. Innermost, every answer waits until what it could show is
        // durable.
        let registry = Arc::clone(self.copies.registry());
        let public: urd_rpc::Public = Arc::new(move |name| registry.is_public(name));
        let ready: Arc<dyn connectrpc::Interceptor> =
            Arc::new(crate::found::Ready(Arc::clone(&self.copies)));
        let guard =
            Guard::repositories(self.env.clone(), Arc::clone(&self.verifier)).with_public(public);
        let options = ServiceOptions::default()
            .with_interceptor(Arc::clone(&admission))
            .with_interceptor(Arc::clone(&ready))
            .with_interceptor(Arc::new(crate::found::Synced::new(
                guard,
                Arc::clone(&self.copies),
            )))
            .with_interceptor(Arc::new(Opener(Arc::clone(repos))))
            .with_interceptor(Arc::new(Settle::<E>::new()))
            .with_time_limit(limits.call_time);
        // Before every interceptor, the repository of each call found once, by its id.
        let copies = Arc::clone(&self.copies);
        let finding = tower::layer::layer_fn(move |inner| {
            crate::found::Finding::new(inner, Arc::clone(&copies))
        });
        let repos_router = Logged::new(Metered::new(
            self.signing(
                urd_rpc::router_with(Resolver(Arc::clone(repos)), &options),
                repos,
                &admission,
                addresses,
            )
            .route("/healthz", health(accepting))
            .layer(finding),
            budget.clone(),
        ));
        let admin_router = Logged::new(Metered::new(
            admin::router(
                (
                    Arc::clone(repos),
                    cluster::ClusterAdmin::new(
                        self.env.clone(),
                        &self.dir,
                        self.cluster.clone(),
                        Arc::clone(&self.directory),
                    ),
                ),
                &[
                    admission,
                    ready,
                    Arc::new(crate::found::Synced::new(
                        Guard::server(self.env.clone(), Arc::clone(&self.verifier), Op::Admin),
                        Arc::clone(&self.copies),
                    )),
                ],
                (limits.call_time, self.config.trash.days),
            )
            .route("/healthz", health(accepting)),
            budget,
        ));
        (repos_router, admin_router)
    }

    /// `router`, with the services of signing in, of users, of minted tokens and of the
    /// repositories of `repos` beside the repositories' own, each call through `admission`
    /// first, sign-ins taken at `addresses`: none if it is empty, which the log says.
    fn signing<A: RepoApi + 'static>(
        &self,
        router: axum::Router,
        repos: &Arc<Repos<E, A>>,
        admission: &Arc<dyn connectrpc::Interceptor>,
        addresses: Vec<String>,
    ) -> axum::Router {
        let time_limit = self.config.limits.call_time;
        if addresses.is_empty() {
            tracing::warn!(target: "urdd::login", "{}", login::OFF);
        } else {
            tracing::info!(
                target: "urdd::login",
                "signing in with an SSH key at {}",
                addresses.join(", ")
            );
        }
        let login = Arc::new(Login::new(
            self.env.clone(),
            Arc::clone(&self.copies),
            Arc::clone(&self.key),
            self.config.login.clone(),
            addresses,
        ));
        let auth = urd_proto::auth::v1::AuthServer::new(login::Service(Arc::clone(&login)));
        let people = urd_proto::users::v1::UsersServer::new(accounts::Service::new(
            self.env.clone(),
            Arc::clone(&self.copies),
            Arc::clone(&self.verifier),
            login,
        ));
        let mints =
            urd_proto::auth::v1::TokensServer::new(minting::Service(Arc::new(Minter::new(
                self.env.clone(),
                Arc::clone(&self.copies),
                Arc::clone(&self.key),
                Arc::clone(&self.verifier),
            ))));
        // Each call waits until the copy of the registry may answer it, as the
        // repositories' calls do.
        let ready: Arc<dyn connectrpc::Interceptor> =
            Arc::new(crate::found::Ready(Arc::clone(&self.copies)));
        let catalog = urd_proto::repos::v1::ReposServer::new(
            catalog::Service::new(
                self.env.clone(),
                Arc::clone(repos),
                Arc::clone(&self.verifier),
            )
            .with_trash_days(self.config.trash.days),
        );
        router
            .route_service(
                &format!("/{}/{{*method}}", urd_proto::AUTH_SERVICE),
                served(auth, (admission, &ready), time_limit),
            )
            .route_service(
                &format!("/{}/{{*method}}", urd_proto::REPOS_SERVICE),
                served(catalog, (admission, &ready), time_limit),
            )
            .route_service(
                &format!("/{}/{{*method}}", urd_proto::USERS_SERVICE),
                served(people, (admission, &ready), time_limit),
            )
            .route_service(
                &format!("/{}/{{*method}}", urd_proto::TOKENS_SERVICE),
                served(mints, (admission, &ready), time_limit),
            )
    }

    /// Serves `repos` and the admin service on the listeners, and the cluster if given,
    /// until `stop`; then stops, until every repository closed ([`Server::stop`]).
    async fn serve<A, L, M, C, F>(
        &self,
        repos: Arc<Repos<E, A>>,
        (listener, admin, cluster): (L, M, Option<C>),
        stop: F,
    ) -> Result<(), ServeError>
    where
        A: RepoApi + 'static,
        L: Listener,
        M: Listener,
        C: Listener,
        F: Future<Output = ()> + Send,
    {
        let limits = &self.config.limits;
        let accepting = Arc::new(AtomicBool::new(true));
        let addresses = login::addresses(
            &self.config.login.addresses,
            &self.names,
            listener.local_port().ok(),
        );
        let (repos_router, admin_router) = self.services(&repos, &accepting, addresses);
        let listen = address(self.config.listen, listener.local_port().ok());
        let admin_at = address(self.config.admin, admin.local_port().ok());
        let cluster_at = match (&self.config.cluster.listen, &cluster) {
            (Some(at), Some(listener)) => Some(address(*at, listener.local_port().ok())),
            _ => None,
        };
        self.announce(&listen, &admin_at, cluster_at.as_deref())
            .await?;
        let serving = Serving::new(self.env.clone(), limits.calls_per_connection);
        // The server's own tasks, until the stop: the sweep of the trash; the
        // repositories, written in the directory's map as they change; the cluster, its
        // renewals and its revoked certificates. The copies' own, once started, are cut
        // first (see [`Server::copying`]).
        let mut own = vec![
            tokio::spawn(Arc::clone(&repos).sweep(self.config.trash.days)),
            tokio::spawn(directory::register_forever(
                Arc::clone(self.copies.registry()),
                Arc::clone(&self.directory),
            )),
        ];
        own.extend(self.serve_cluster(cluster, cluster_at.as_deref()));
        let mut connections = JoinSet::new();
        let mut accepting_repos = Accepting::new(limits.connections);
        tokio::pin!(stop);
        loop {
            tokio::select! {
                biased;
                () = &mut stop => break,
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
                (slot, accepted) = accepting_repos.next(&listener) => match accepted {
                    Ok(accepted) => {
                        let served = serving.connection(accepted, &repos_router, self.tls.clone());
                        // The slot is the connection's until it ends.
                        connections.spawn(async move {
                            served.await;
                            drop(slot);
                        });
                    }
                    Err(error) => {
                        accepting_repos.failed(&error);
                        tokio::time::sleep(ACCEPT_PAUSE).await;
                    }
                },
                accepted = admin.accept() => match accepted {
                    Ok(accepted) => {
                        connections.spawn(serving.connection(accepted, &admin_router, None));
                    }
                    Err(_) => tokio::time::sleep(ACCEPT_PAUSE).await,
                },
            }
        }
        accepting.store(false, Ordering::SeqCst);
        drop((listener, admin));
        self.stop(&repos, own, &mut connections, &serving).await;
        Ok(())
    }

    /// Stops, once it accepts no more connections, in the order of the module's
    /// documentation: its own tasks `own` cut and waited for, the watches of `repos` ended,
    /// the calls of `connections` and `serving` drained or cut, every repository closed.
    /// The directory's replica closes, and the folder is freed, after it.
    async fn stop<A: RepoApi + 'static>(
        &self,
        repos: &Repos<E, A>,
        own: Vec<tokio::task::JoinHandle<()>>,
        connections: &mut JoinSet<()>,
        serving: &Serving<E>,
    ) {
        let until = tokio::time::Instant::now() + self.config.limits.stop_time;
        let keeping = std::mem::take(&mut *lock(&self.keeping));
        for task in keeping.into_iter().chain(own) {
            task.abort();
            let _ = task.await;
        }
        // A watch lasts until it is ended: ended now, it holds up no connection.
        repos.end_watches();
        tracing::info!(
            connections = connections.len(),
            calls = serving.calls.len(),
            "stopping: no new connection, waiting for the calls in flight"
        );
        wind_down(connections, &serving.calls, &serving.winding, until).await;
        repos.close_all(until).await;
    }
}

/// The value of `mutex`, even if a holder panicked.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the connections of a server share: their settings, the count of their calls, and
/// what tells them to wind down.
struct Serving<E> {
    env: E,
    config: ConnectionConfig,
    /// The calls one connection may have in flight.
    per_connection: u32,
    /// Every call of every connection, wherever it runs.
    calls: Arc<Calls>,
    /// Closed at the stop: each connection waits on it to wind down, as a semaphore that
    /// never gives a permit wakes every waiter once closed.
    winding: Arc<Semaphore>,
}

impl<E: Env> Serving<E> {
    /// The connections of a server in `env`, each with at most `per_connection` calls in
    /// flight.
    fn new(env: E, per_connection: u32) -> Self {
        Self {
            env,
            // A connection may open more streams than it may have calls in flight, so that
            // a call past its limit is refused rather than held back by HTTP/2.
            config: ConnectionConfig::new()
                .with_max_concurrent_streams(per_connection.saturating_mul(2).max(1))
                .with_http2_keepalive_interval(KEEP_ALIVE),
            per_connection,
            calls: Calls::new(),
            winding: Arc::new(Semaphore::new(0)),
        }
    }

    /// Serves the connection `stream` of `peer` with `router`, its calls counted, after the
    /// handshake of TLS if `tls` is given.
    fn connection<S>(
        &self,
        (stream, peer): (S, SocketAddr),
        router: &Logged<Metered<axum::Router>>,
        tls: Option<TlsAcceptor>,
    ) -> impl Future<Output = ()> + Send + 'static
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        connection(
            stream,
            peer,
            Tracked::new(self.env.clone(), router.clone(), Arc::clone(&self.calls)),
            tls,
            self.config.clone(),
            self.per_connection,
            Arc::clone(&self.winding),
        )
    }
}

impl<E: Env> Server<E> {
    /// Writes in the data folder that the server serves at `listen`, its admin service at
    /// `admin`, and its cluster at `cluster` if it serves one; and says so in the log.
    async fn announce(
        &self,
        listen: &str,
        admin: &str,
        cluster: Option<&str>,
    ) -> Result<(), ServeError> {
        folder::write_serving_all(&self.env, &self.dir, (listen, admin), cluster).await?;
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        tracing::info!(
            dir = %self.dir.display(),
            "serving on {scheme}://{listen}, the admin service on http://{admin}"
        );
        if self.tls.is_none() && !self.config.listen.ip().is_loopback() {
            tracing::warn!(
                "--insecure-plain: serving plain HTTP on {listen}, which is not a loopback \
                 address: anyone on the network between can read and change the repositories"
            );
        }
        Ok(())
    }

    /// Starts the tasks of the cluster on `listener`, at `at`, if the server serves one:
    /// its listener, its renewals, its list of revoked certificates read again.
    fn serve_cluster<C: Listener>(
        &self,
        listener: Option<C>,
        at: Option<&str>,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        let (Some(node), Some(listener), Some(at)) = (&self.cluster, listener, at) else {
            if self.cluster.is_some() {
                tracing::warn!(target: "urdd::cluster", "the cluster is configured, and the server was given no listener for it");
            }
            return Vec::new();
        };
        let identity = node.links().identity();
        tracing::info!(
            target: "urdd::cluster",
            node = %identity.peer().node,
            roles = %identity.peer().roles,
            authority = node.holds_authority(),
            until = %cluster::shown(identity.validity().not_after),
            "serving the cluster on {at}"
        );
        if self.env.now() > identity.validity().not_after {
            tracing::error!(
                target: "urdd::cluster",
                "this node's certificate of the cluster has expired: no link opens with it; \
                 join the cluster again, with a new token"
            );
        }
        vec![
            tokio::spawn(Arc::clone(node).serve(listener)),
            tokio::spawn(Arc::clone(node).keep_renewed()),
            tokio::spawn(Arc::clone(node).keep_looking()),
        ]
    }
}

/// What the server's loop knows of the connections of its repositories' listener: the slots
/// of those it serves at once, and when its log last said they were all taken, and that a
/// connection could not be accepted.
struct Accepting {
    slots: Arc<Semaphore>,
    limit: u32,
    full_said: Option<tokio::time::Instant>,
    failed_said: Option<tokio::time::Instant>,
}

impl Accepting {
    /// Up to `limit` connections at once.
    fn new(limit: u32) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(limit as usize)),
            limit,
            full_said: None,
            failed_said: None,
        }
    }

    /// The next connection of `listener`, once a slot is free, and the slot it takes:
    /// until then, connections wait in the listening socket's queue.
    async fn next<L: Listener>(
        &mut self,
        listener: &L,
    ) -> (
        Option<tokio::sync::OwnedSemaphorePermit>,
        std::io::Result<(L::Stream, SocketAddr)>,
    ) {
        let mut slot = Arc::clone(&self.slots).try_acquire_owned().ok();
        if slot.is_none() {
            if said_now(&mut self.full_said) {
                tracing::warn!(
                    limit = self.limit,
                    "the server serves as many connections as it may (limits.connections): \
                     new ones wait to be accepted until one ends"
                );
            }
            // The semaphore is never closed.
            slot = Arc::clone(&self.slots).acquire_owned().await.ok();
        }
        (slot, listener.accept().await)
    }

    /// Says in the log that a connection could not be accepted for `error`, unless it said
    /// so less than [`SAID_EVERY`] ago.
    fn failed(&mut self, error: &std::io::Error) {
        if said_now(&mut self.failed_said) {
            tracing::warn!(
                %error,
                "a connection could not be accepted: trying again every {} ms; past the limit \
                 of open files, raise it or lower limits.connections",
                ACCEPT_PAUSE.as_millis()
            );
        }
    }
}

/// Whether to say now what was last said at `last`, at most every [`SAID_EVERY`]: if so,
/// marks it said now.
fn said_now(last: &mut Option<tokio::time::Instant>) -> bool {
    let now = tokio::time::Instant::now();
    if last.is_some_and(|last| now.duration_since(last) < SAID_EVERY) {
        return false;
    }
    *last = Some(now);
    true
}

/// Asks each connection of `connections` to end once its calls in flight are answered, and
/// waits for them and for every call of `calls` until `until`; then cuts those left, and
/// waits for them to end, saying so if that takes longer than [`CUT_CALLS_END`].
async fn wind_down(
    connections: &mut JoinSet<()>,
    calls: &Calls,
    winding: &Semaphore,
    until: tokio::time::Instant,
) {
    winding.close();
    let drained = tokio::time::timeout_at(until, async {
        while connections.join_next().await.is_some() {}
        calls.ended().await;
    })
    .await;
    if drained.is_err() {
        tracing::warn!(
            connections = connections.len(),
            calls = calls.len(),
            "calls still in flight at the stop's time limit: cut"
        );
        calls.cut();
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        // A call cut ends at its next wait, which the drop of its connection brings: h2
        // wakes every stream of a connection gone. One still running a second later hangs.
        if tokio::time::timeout(CUT_CALLS_END, calls.ended())
            .await
            .is_err()
        {
            tracing::warn!(
                calls = calls.len(),
                "calls cut at the stop still run a second later: waiting for them"
            );
            calls.ended().await;
        }
    }
}

/// The address `configured`, with the port `bound` if the listener has one.
fn address(configured: SocketAddr, bound: Option<u16>) -> String {
    SocketAddr::new(configured.ip(), bound.unwrap_or(configured.port())).to_string()
}

/// The route of the health check: 200 while the server accepts calls, 503 once it stops.
fn health(accepting: &Arc<AtomicBool>) -> axum::routing::MethodRouter {
    let accepting = Arc::clone(accepting);
    get(move || {
        let accepting = accepting.load(Ordering::SeqCst);
        async move {
            if accepting {
                (StatusCode::OK, "ok\n")
            } else {
                (StatusCode::SERVICE_UNAVAILABLE, "stopping\n")
            }
        }
    })
}

/// The engine over the stores of `coalescer`, opening: telling `workspaces` of each move of a
/// workspace once a barrier made it durable, so that the watches never wait at a barrier
/// for it, nor make one, and landing, each on a task of `tasks`, the repository's set,
/// which its closing ends; committing what it lands and grafts as `committer`, within the
/// bounds `land`, its lands onto each ref in batches, each batch answered once one barrier
/// made it durable, the files both a stack and its ref changed merged with `merger`; with
/// each removal of a region that stopped half way finished first, or left for the next
/// opening if the store fails; and, in the background, the copies of the history of
/// regions' folders, each time a region needs one and at the opening, for those a stop or a
/// failure cut, the learning from lands, each time one leaves something to learn, and the
/// drops of workspaces past the expiry someone set and the sweeps of the trash, which keeps
/// a workspace's bubble `trash_days` days.
fn open_engine<E: Env>(
    env: E,
    (coalescer, workspaces, tasks): (&Arc<Coalescer<E>>, WorkspaceFeed, Arc<Tasks>),
    committer: Person,
    land: &Land,
    merger: Arc<dyn LandMerger>,
    trash_days: u32,
) -> Opening<Engine<E, Objects<E>, impl MetaBackend + use<E>>> {
    let (objects, meta) = (coalescer.objects(), coalescer.meta());
    let durable = Arc::clone(coalescer);
    let settled = Arc::clone(coalescer);
    let limits = LandLimits {
        max_file_bytes: land.max_file_bytes,
        max_files: land.max_files,
        merge_time: land.merge_time,
        ..LandLimits::default()
    };
    let batch = usize::try_from(land.batch).unwrap_or(usize::MAX);
    Box::pin(async move {
        let wake = Arc::new(Notify::new());
        let woken = Arc::clone(&wake);
        let lessons = Arc::new(Notify::new());
        let taught = Arc::clone(&lessons);
        let telling = Arc::clone(&tasks);
        let engine = Engine::open(env, objects, meta).await?;
        let engine = engine
            .on_region_copy(move || woken.notify_one())
            .on_workspace_move(move |name, entry| {
                // Told on a task of its own, a move may come after a later one: the watch
                // reads what lies between from the log.
                let (feed, settled) = (workspaces.clone(), Arc::clone(&settled));
                let (name, entry) = (name.clone(), entry.clone());
                telling.spawn(async move {
                    if settled.durable().await.is_ok() {
                        feed.moved(&name, &entry);
                    }
                });
            })
            .on_learn(move || taught.notify_one())
            .with_committer(committer)
            .with_land_limits(limits)
            .with_merger(merger)
            .with_lander(Arc::new(Landers::new(batch, Some(durable), Some(tasks))))
            .with_trash_days(trash_days)
            .serving();
        match engine.finish_region_removals().await {
            Ok(dropped) => {
                for region in dropped {
                    tracing::info!(%region, "finished the removal of a region");
                }
            }
            Err(error) => tracing::warn!(
                "the removal of a region stopped half way, and is finished at the next \
                 opening: {error}"
            ),
        }
        let (copying, learning, sweeping) = (engine.clone(), engine.clone(), engine.clone());
        let background = Box::pin(async move {
            tokio::join!(
                copies(copying, wake),
                learns(learning, lessons),
                sweeps(sweeping)
            );
        });
        Ok(Opened {
            engine,
            background: Some(background),
        })
    })
}

/// How often the workspaces past their expiry are dropped, and the trash swept.
const SWEEP_EVERY: Duration = Duration::from_mins(10);

/// Drops the workspaces of `engine` past the expiry someone set, and sweeps the bubbles out
/// of the trash once their days there are over: at the opening, then every
/// [`SWEEP_EVERY`], until the stop ends it. Each step runs again at once while it finds a
/// full batch. A failure is logged and left to the next turn: nothing is removed that was
/// not dropped, and nothing dropped is lost before its days are over.
async fn sweeps<E: Env, O: ObjectBackend, M: MetaBackend>(engine: Engine<E, O, M>) {
    loop {
        loop {
            match engine.drop_expired().await {
                Ok(dropped) => {
                    for name in &dropped {
                        tracing::info!(workspace = %name, "dropped a workspace past its expiry");
                    }
                    if dropped.len() < urd_engine::SWEEP_BATCH {
                        break;
                    }
                }
                Err(error) => {
                    tracing::warn!("dropping the workspaces past their expiry failed: {error}");
                    break;
                }
            }
        }
        loop {
            match engine.sweep_trash().await {
                Ok(removed) => {
                    if removed > 0 {
                        tracing::info!(removed, "removed bubbles from the trash");
                    }
                    if removed < urd_engine::SWEEP_BATCH {
                        break;
                    }
                }
                Err(error) => {
                    tracing::warn!("sweeping the trash failed, and goes on later: {error}");
                    break;
                }
            }
        }
        tokio::time::sleep(SWEEP_EVERY).await;
    }
}

/// How long the copies wait after a failure before they run again, unless a region needs
/// one sooner.
const COPY_RETRY: Duration = Duration::from_secs(30);

/// Runs the copies of the history of regions' folders that `engine`'s repository waits for,
/// then again each time `wake` says a region needs one, until the stop ends it.
async fn copies<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: Engine<E, O, M>,
    wake: Arc<Notify>,
) {
    loop {
        match engine.copy_regions().await {
            Ok(active) => {
                for region in active {
                    tracing::info!(%region, "copied the history of the region's folder into it: active");
                }
                wake.notified().await;
            }
            Err(error) => {
                tracing::warn!(
                    "the copy of the history of a region's folder stopped, and goes on later: \
                     {error}"
                );
                tokio::select! {
                    biased;
                    () = wake.notified() => {}
                    () = tokio::time::sleep(COPY_RETRY) => {}
                }
            }
        }
    }
}

/// Learns from the lands of `engine` that leave something to learn, each time `wake` says
/// one did, until the stop ends it: off the lands, which never wait for it. A failure loses
/// what it was learning, and nothing else.
async fn learns<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: Engine<E, O, M>,
    wake: Arc<Notify>,
) {
    loop {
        wake.notified().await;
        loop {
            match engine.learn().await {
                Ok(learnt) => {
                    if learnt.kept > 0 {
                        tracing::debug!(
                            lands = learnt.lands,
                            kept = learnt.kept,
                            "learned resolutions from lands"
                        );
                    }
                    if learnt.left == 0 {
                        break;
                    }
                }
                Err(error) => {
                    tracing::warn!("learning from a land failed, and is lost: {error}");
                    break;
                }
            }
        }
    }
}

/// The engine `engine`, acting for `user`, the caller a token named, who writes the
/// repository if `writes`: the workspaces it makes are the user's, the moves it makes say
/// the user made them, it reads and writes a region's contents only for the region's
/// people, and its attestations say whether the user writes the repository.
fn acting<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    user: &str,
    writes: bool,
) -> Engine<E, O, M> {
    engine.clone().checked_for(user).writing(writes)
}

/// The engine `engine`, acting in the workspace `name` that a call names (see
/// [`urd_rpc::InWorkspace`]): what it writes goes to the workspace's bubble.
fn in_workspace<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
) -> Engine<E, O, M> {
    engine.in_workspace(name)
}

/// Resolves once `winding` is closed, at the stop.
async fn wound(winding: Arc<Semaphore>) {
    // Never a permit: this returns once the semaphore is closed.
    drop(winding.acquire().await);
}

/// Serves one connection with `service`, after the handshake of TLS if `tls` is given, until
/// it closes, or ends its calls once `winding` is closed; then lingers on it if its client
/// had not ended its side.
async fn connection<E: Env, S>(
    stream: S,
    peer: SocketAddr,
    service: Tracked<E, Logged<Metered<axum::Router>>>,
    tls: Option<TlsAcceptor>,
    config: ConnectionConfig,
    per_connection: u32,
    winding: Arc<Semaphore>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut info = ConnectionInfo::new().with_peer_addr(peer);
    info.extensions_mut()
        .insert(ConnectionSlots(Arc::new(Semaphore::new(
            per_connection as usize,
        ))));
    // Kept below TLS: what comes after the close is thrown away undecrypted.
    let (stream, returned) = linger::kept(stream);
    let wound_down = wound(Arc::clone(&winding));
    match tls {
        Some(acceptor) => {
            let Ok(Ok(stream)) = tokio::time::timeout(HANDSHAKE, acceptor.accept(stream)).await
            else {
                return;
            };
            serve_connection(stream, info, service, config, wound_down).await;
        }
        None => {
            serve_connection(stream, info, service, config, wound_down).await;
        }
    }
    if let Some(left) = returned.take() {
        linger::linger(left, wound(winding)).await;
    }
}

/// What puts in a request the authority its client named.
type WithAuthority = fn(http::Request<axum::body::Body>) -> http::Request<axum::body::Body>;

/// The service of `dispatcher`, each call through `admission`, then `ready`, which holds
/// it until the copy of the registry may answer it, and cut at `time_limit`, its request
/// carrying the authority its client named.
fn served<D: connectrpc::Dispatcher>(
    dispatcher: D,
    (admission, ready): (
        &Arc<dyn connectrpc::Interceptor>,
        &Arc<dyn connectrpc::Interceptor>,
    ),
    time_limit: Duration,
) -> tower::util::MapRequest<connectrpc::ConnectRpcService<D>, WithAuthority> {
    let service = connectrpc::ConnectRpcService::new(dispatcher)
        .with_deadline_policy(
            connectrpc::DeadlinePolicy::new()
                .with_max(time_limit)
                .with_default_timeout(time_limit),
        )
        .with_interceptor_arc(Arc::clone(admission))
        .with_interceptor_arc(Arc::clone(ready));
    let authority: WithAuthority = login::with_authority;
    tower::util::MapRequest::new(service, authority)
}

/// Why a server's lands merge without the syntax step when it was given no workers.
const NO_WORKERS: &str = "the server was given no workers of the syntax merge";

/// The syntax-tree step of the merges of lands: workers of the program, where the sandbox
/// is built.
#[cfg(target_os = "linux")]
type Syntax = crate::syntax::Merger;

#[cfg(target_os = "linux")]
impl Syntax {
    /// The merger of lands bounded by `land`, its workers running `program` (the running
    /// program if `None`).
    fn of_land(land: &Land, program: Option<PathBuf>) -> Self {
        let spares = usize::try_from(land.spares).unwrap_or(usize::MAX);
        let workers = crate::syntax::default_workers().max(spares);
        Self::new(crate::syntax::workers(
            workers,
            crate::syntax::DEFAULT_TIMEOUT,
            spares,
            program,
        ))
    }
}

/// The syntax-tree step of the merges of lands, where the sandbox is not built: none, said
/// once in the log; the lands merge without it.
#[cfg(not(target_os = "linux"))]
struct Syntax(&'static str);

#[cfg(not(target_os = "linux"))]
impl Syntax {
    const OFF: &'static str = "the sandbox of the syntax merge is built on Linux only";

    fn of_land(_: &Land, _: Option<PathBuf>) -> Self {
        tracing::warn!(why = Self::OFF, "lands merge without the syntax step");
        Self(Self::OFF)
    }

    fn without(why: &'static str) -> Self {
        Self(why)
    }

    #[allow(
        clippy::unused_self,
        reason = "the same calls as where the sandbox is built"
    )]
    fn prepare(&self) {}

    fn off(&self) -> Option<String> {
        Some(self.0.to_owned())
    }
}

#[cfg(not(target_os = "linux"))]
impl LandMerger for Syntax {
    fn syntax(&self) -> urd_engine::SyntaxFuture {
        Box::pin(std::future::ready(None))
    }
}
