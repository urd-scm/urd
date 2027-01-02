//! The admin service, `urd.admin.v1.Admin`: make a repository, list them, and the rest of
//! their life; remove a node of the cluster. And its client, with the commands that use it
//! or, when no server holds the folder, work on the folder themselves.
//!
//! A call needs an admin token of every repository. The server also serves the service on a
//! listener of its own, bound to a loopback address (the configuration refuses any other),
//! and refuses a call from any peer that is not on the loopback. A command finds it at the
//! address the server wrote in the data folder ([`folder::SERVING_FILE`]), and mints its
//! own token with the folder's key.

use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use connectrpc::{
    ConnectError, ConnectRpcService, DeadlinePolicy, ErrorCode, Interceptor, RequestContext,
    RequestHead, Response, ServiceRequest, ServiceResult,
};
use http::header::AUTHORIZATION;
use http::{HeaderValue, Uri};
use hyper_util::rt::TokioIo;
use urd_auth::{Op, Repos as Reached, Token};
use urd_engine::RepoApi;
use urd_env::{Env, Net as _};

use crate::catalog::{life_refused, not_found};
use crate::folder::{self, CreateError, FolderError};
use crate::lifecycle::{self, LifeError};
use crate::making::{self, MakeError, Making};
use crate::names::RepoName;
use crate::pb;
use crate::registry::{Record, Registry, RepoId};
use crate::repos::Repos;
use crate::tokens::{self, MintError};

/// The name of the service, as it appears in the path of a call.
pub const SERVICE: &str = "urd.admin.v1.Admin";

/// The most names a page of the list gives.
pub const MAX_PAGE: u32 = 1000;

/// How long the client waits for an answer.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Who the token a command mints for itself says holds it.
pub const COMMAND_USER: &str = "urdd";

/// How long the token a command mints for itself lasts.
const COMMAND_TTL: Duration = Duration::from_mins(5);

/// The service, over the repositories of a server, which keeps a repository in the trash
/// `trash_days` days.
pub(crate) struct Service<E: Env, A> {
    repos: Arc<Repos<E, A>>,
    trash_days: u32,
    /// What removes a node from the server's cluster, and shows it.
    cluster: crate::cluster::ClusterAdmin<E>,
}

/// The router of the admin service: the service, with `interceptors` after the check of the
/// peer, each call cut at `time_limit`; the repositories kept in the trash `trash_days`
/// days; the nodes of the cluster removed and shown by `cluster`.
pub(crate) fn router<E: Env, A: RepoApi + 'static>(
    (repos, cluster): (Arc<Repos<E, A>>, crate::cluster::ClusterAdmin<E>),
    interceptors: &[Arc<dyn Interceptor>],
    (time_limit, trash_days): (Duration, u32),
) -> axum::Router {
    let service = Service {
        repos,
        trash_days,
        cluster,
    };
    let mut service = ConnectRpcService::new(pb::AdminServer::new(service))
        .with_deadline_policy(
            DeadlinePolicy::new()
                .with_max(time_limit)
                .with_default_timeout(time_limit),
        )
        .with_interceptor(LoopbackOnly);
    for interceptor in interceptors {
        service = service.with_interceptor_arc(Arc::clone(interceptor));
    }
    axum::Router::new().fallback_service(service)
}

/// The interceptor that refuses a call from a peer that is not on the loopback.
struct LoopbackOnly;

#[connectrpc::async_trait]
impl Interceptor for LoopbackOnly {
    async fn intercept_head(&self, head: &mut RequestHead<'_>) -> Result<(), ConnectError> {
        match head.peer_addr() {
            Some(peer) if peer.ip().to_canonical().is_loopback() => Ok(()),
            _ => Err(ConnectError::permission_denied(
                "the admin service answers only its own machine",
            )),
        }
    }
}

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl<E: Env, A: RepoApi + 'static> pb::Admin for Service<E, A> {
    fn create_repository(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::CreateRepositoryRequest>,
    ) -> impl Future<Output = ServiceResult<pb::CreateRepositoryResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let name = RepoName::new(request.name.as_str())
                .map_err(|why| ConnectError::invalid_argument(why.to_string()))?;
            match self.repos.create(&by_program(name)).await {
                Ok(_) => Response::ok(pb::CreateRepositoryResponse::default()),
                Err(MakeError::Exists { id, made_by }) => {
                    let by = match made_by.as_str() {
                        "" => String::new(),
                        by => format!(", made by {by}"),
                    };
                    Err(ConnectError::already_exists(format!(
                        "a repository named {:?} is there already: {id}{by}",
                        request.name
                    )))
                }
                Err(error) => Err(ConnectError::unavailable(error.to_string())),
            }
        }
    }

    fn list_repositories(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ListRepositoriesRequest>,
    ) -> impl Future<Output = ServiceResult<pb::ListRepositoriesResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let limit = match request.limit {
                0 => MAX_PAGE,
                limit => limit.min(MAX_PAGE),
            };
            let (page, more) = self.repos.registry().list(
                (request.after.as_deref(), limit as usize),
                request.trashed,
                |_| true,
            );
            let records: Vec<&Record> = page.iter().map(|entry| &entry.record).collect();
            Response::ok(pb::ListRepositoriesResponse {
                names: records
                    .iter()
                    .map(|record| record.name.as_str().to_owned())
                    .collect(),
                repositories: records
                    .iter()
                    .map(|record| listed(record, self.trash_days))
                    .collect(),
                more,
                ..Default::default()
            })
        }
    }

    fn rename_repository(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::RenameRepositoryRequest>,
    ) -> impl Future<Output = ServiceResult<pb::RenameRepositoryResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let name = request.name.as_str();
            let to = RepoName::new(request.new_name.as_str())
                .map_err(|why| ConnectError::invalid_argument(why.to_string()))?;
            let id = self.live(name)?;
            self.repos
                .rename(id, &to)
                .await
                .map_err(|error| match error {
                    LifeError::Taken(_) => life_refused(to.as_str(), error),
                    error => life_refused(name, error),
                })?;
            Response::ok(pb::RenameRepositoryResponse::default())
        }
    }

    fn delete_repository(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::DeleteRepositoryRequest>,
    ) -> impl Future<Output = ServiceResult<pb::DeleteRepositoryResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let name = request.name.as_str();
            let id = self.live(name)?;
            self.repos
                .delete(id)
                .await
                .map_err(|error| life_refused(name, error))?;
            Response::ok(pb::DeleteRepositoryResponse::default())
        }
    }

    fn restore_repository(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::RestoreRepositoryRequest>,
    ) -> impl Future<Output = ServiceResult<pb::RestoreRepositoryResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let name = request.name.as_str();
            let id = self.restorable(name)?;
            self.repos
                .restore(id)
                .await
                .map_err(|error| life_refused(name, error))?;
            Response::ok(pb::RestoreRepositoryResponse::default())
        }
    }

    fn purge_repository(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::PurgeRepositoryRequest>,
    ) -> impl Future<Output = ServiceResult<pb::PurgeRepositoryResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let name = request.name.as_str();
            let id = self.restorable(name)?;
            self.repos
                .purge(id)
                .await
                .map_err(|error| life_refused(name, error))?;
            Response::ok(pb::PurgeRepositoryResponse::default())
        }
    }

    fn remove_node(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::RemoveNodeRequest>,
    ) -> impl Future<Output = ServiceResult<pb::RemoveNodeResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let node: urd_ca::NodeId = request
                .node
                .parse()
                .map_err(|error| ConnectError::invalid_argument(format!("the node: {error}")))?;
            let revoked = self.cluster.remove(node).await.map_err(removal_refused)?;
            Response::ok(pb::RemoveNodeResponse {
                revoked: u32::try_from(revoked).unwrap_or(u32::MAX),
                ..Default::default()
            })
        }
    }

    fn drain_node(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::DrainNodeRequest>,
    ) -> impl Future<Output = ServiceResult<pb::DrainNodeResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let node: urd_ca::NodeId = request
                .node
                .parse()
                .map_err(|error| ConnectError::invalid_argument(format!("the node: {error}")))?;
            let placement = self.cluster.drain(node).await?;
            Response::ok(pb::DrainNodeResponse {
                placement,
                ..Default::default()
            })
        }
    }

    async fn cluster_status(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::ClusterStatusRequest>,
    ) -> ServiceResult<pb::ClusterStatusResponse> {
        Response::ok(self.cluster.status().await?)
    }
}

/// The refusal of a removal of a node, as the admin service answers it.
fn removal_refused(error: crate::cluster::ClusterError) -> ConnectError {
    use crate::cluster::ClusterError as E;
    match error {
        E::NotAuthority { .. } | E::NoCluster { .. } => {
            ConnectError::failed_precondition(error.to_string())
        }
        E::Invalid(why) => ConnectError::invalid_argument(why),
        error => {
            tracing::warn!(target: "urdd::cluster", "a removal of a node failed: {error}");
            ConnectError::unavailable(error.to_string())
        }
    }
}

impl<E: Env, A: RepoApi + 'static> Service<E, A> {
    /// The id of the live repository `name`, by its name or an old name.
    fn live(&self, name: &str) -> Result<RepoId, ConnectError> {
        self.repos
            .registry()
            .resolve(name)
            .map(|entry| entry.record.id)
            .ok_or_else(|| not_found(name))
    }

    /// The id of the repository `name` in the trash, or else live.
    fn restorable(&self, name: &str) -> Result<RepoId, ConnectError> {
        let registry = self.repos.registry();
        registry
            .trashed(name)
            .or_else(|| registry.resolve(name))
            .map(|entry| entry.record.id)
            .ok_or_else(|| not_found(name))
    }
}

/// The repository of `record` as the list gives it, kept in the trash `trash_days` days.
fn listed(record: &Record, trash_days: u32) -> pb::Repository {
    let deleted = record.deleted.unwrap_or_default();
    let purged = match record.deleted {
        Some(deleted) => deleted.saturating_add(u64::from(trash_days).saturating_mul(DAY)),
        None => 0,
    };
    pb::Repository {
        name: record.name.as_str().to_owned(),
        id: record.id.to_string(),
        old_names: record
            .old_names
            .iter()
            .map(|name| name.as_str().to_owned())
            .collect(),
        deleted: i64::try_from(deleted).unwrap_or(i64::MAX),
        purged: i64::try_from(purged).unwrap_or(i64::MAX),
        ..Default::default()
    }
}

/// How long a day is, in seconds.
const DAY: u64 = 24 * 60 * 60;

/// The repository `name` to make for a command of the program: private, with no grant, made
/// by no user's token.
fn by_program(name: RepoName) -> Making {
    Making {
        name,
        public: false,
        grants: Vec::new(),
        by: String::new(),
    }
}

/// The names of the repositories of `registry` after `after`, in order, at most `limit`;
/// and whether there are more.
fn names(registry: &Registry, after: Option<&str>, limit: usize) -> (Vec<String>, bool) {
    let (page, more) = registry.list((after, limit), false, |_| true);
    let names = page
        .iter()
        .map(|entry| entry.record.name.as_str().to_owned())
        .collect();
    (names, more)
}

/// Why a call of the admin service failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdminError {
    /// Its code, as Connect names it.
    pub code: ErrorCode,
    /// What the server or the network said.
    pub message: String,
}

impl fmt::Display for AdminError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.message, self.code.as_str())
    }
}

impl std::error::Error for AdminError {}

impl From<ConnectError> for AdminError {
    fn from(error: ConnectError) -> Self {
        Self {
            code: error.code,
            message: error
                .message
                .clone()
                .unwrap_or_else(|| error.code.as_str().to_owned()),
        }
    }
}

/// A client of the admin service of a server.
#[derive(Clone)]
pub struct AdminClient {
    client: pb::AdminClient<SharedHttp2Connection>,
}

impl fmt::Debug for AdminClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminClient").finish_non_exhaustive()
    }
}

impl AdminClient {
    /// The admin service at `address`, such as `127.0.0.1:7701`, reached through the
    /// network of `env`. Nothing is sent until the first call.
    ///
    /// # Errors
    ///
    /// If `address` is not an IP address and a port.
    pub fn new<E: Env>(env: &E, address: &str) -> Result<Self, AdminError> {
        let invalid = || AdminError {
            code: ErrorCode::InvalidArgument,
            message: format!("{address:?} is not an IP address and a port"),
        };
        let at: std::net::SocketAddr = address.parse().map_err(|_| invalid())?;
        let uri: Uri = format!("http://{at}").parse().map_err(|_| invalid())?;
        let (net, host, port) = (env.net().clone(), at.ip().to_string(), at.port());
        let connector = tower::service_fn(move |_: Uri| {
            let (net, host) = (net.clone(), host.clone());
            async move {
                let stream = net.connect(&host, port).await?;
                Ok::<_, io::Error>(TokioIo::new(stream))
            }
        });
        let connection = Http2Connection::builder()
            .establishment_timeout(TIMEOUT)
            .lazy_with_connector(connector, uri.clone())
            .shared(16);
        let config = ClientConfig::new(uri).with_default_timeout(TIMEOUT);
        Ok(Self {
            client: pb::AdminClient::new(connection, config),
        })
    }

    /// The same client, which sends `token` with each call: the service takes an admin
    /// token of every repository, and refuses others with `permission_denied`, or
    /// `unauthenticated` when the token is not a good one.
    #[must_use]
    pub fn with_token(mut self, token: &Token) -> Self {
        if let Ok(mut value) = HeaderValue::try_from(format!("Bearer {}", token.as_str())) {
            value.set_sensitive(true);
            let mut headers = self.client.config().default_headers().clone();
            headers.insert(AUTHORIZATION, value);
            let config = self.client.config().clone().with_default_headers(headers);
            *self.client.config_mut() = config;
        }
        self
    }

    /// Makes the repository `name`.
    ///
    /// # Errors
    ///
    /// [`AdminError`] with the server's code: `already_exists`, `invalid_argument`,
    /// `unavailable`; or that of a failure of the network.
    pub async fn create(&self, name: &str) -> Result<(), AdminError> {
        self.client
            .create_repository(pb::CreateRepositoryRequest {
                name: name.to_owned(),
                ..Default::default()
            })
            .await?;
        Ok(())
    }

    /// The names of every repository, in order: page after page.
    ///
    /// # Errors
    ///
    /// [`AdminError`] if a call fails.
    pub async fn list(&self) -> Result<Vec<String>, AdminError> {
        let mut names: Vec<String> = Vec::new();
        loop {
            let page = self
                .client
                .list_repositories(pb::ListRepositoriesRequest {
                    after: names.last().cloned(),
                    limit: MAX_PAGE,
                    ..Default::default()
                })
                .await?
                .into_owned();
            let empty = page.names.is_empty();
            names.extend(page.names);
            if !page.more || empty {
                return Ok(names);
            }
        }
    }

    /// The repositories in the trash, in the order of names: page after page.
    ///
    /// # Errors
    ///
    /// [`AdminError`] if a call fails.
    pub async fn list_trashed(&self) -> Result<Vec<Trashed>, AdminError> {
        let mut trashed: Vec<Trashed> = Vec::new();
        loop {
            let page = self
                .client
                .list_repositories(pb::ListRepositoriesRequest {
                    after: trashed.last().map(|repo| repo.name.clone()),
                    limit: MAX_PAGE,
                    trashed: true,
                    ..Default::default()
                })
                .await?
                .into_owned();
            let empty = page.repositories.is_empty();
            trashed.extend(page.repositories.into_iter().map(|repo| Trashed {
                name: repo.name,
                id: repo.id,
                old_names: repo.old_names,
                deleted: u64::try_from(repo.deleted).unwrap_or_default(),
                purged: u64::try_from(repo.purged).unwrap_or_default(),
            }));
            if !page.more || empty {
                return Ok(trashed);
            }
        }
    }

    /// Renames the live repository `name`, by its name or an old name, `to`.
    ///
    /// # Errors
    ///
    /// [`AdminError`] with the server's code: `not_found`, `already_exists`,
    /// `invalid_argument`, `unavailable`; or that of a failure of the network.
    pub async fn rename(&self, name: &str, to: &str) -> Result<(), AdminError> {
        self.client
            .rename_repository(pb::RenameRepositoryRequest {
                name: name.to_owned(),
                new_name: to.to_owned(),
                ..Default::default()
            })
            .await?;
        Ok(())
    }

    /// Deletes the live repository `name` to the trash.
    ///
    /// # Errors
    ///
    /// [`AdminError`] with the server's code: `not_found`, `unavailable`; or that of a
    /// failure of the network.
    pub async fn delete(&self, name: &str) -> Result<(), AdminError> {
        self.client
            .delete_repository(pb::DeleteRepositoryRequest {
                name: name.to_owned(),
                ..Default::default()
            })
            .await?;
        Ok(())
    }

    /// Restores the repository `name` from the trash.
    ///
    /// # Errors
    ///
    /// As [`delete`](Self::delete).
    pub async fn restore(&self, name: &str) -> Result<(), AdminError> {
        self.client
            .restore_repository(pb::RestoreRepositoryRequest {
                name: name.to_owned(),
                ..Default::default()
            })
            .await?;
        Ok(())
    }

    /// Purges the repository `name`, live or in the trash, for good: answered once the
    /// purge began, which the server finishes.
    ///
    /// # Errors
    ///
    /// As [`delete`](Self::delete).
    pub async fn purge(&self, name: &str) -> Result<(), AdminError> {
        self.client
            .purge_repository(pb::PurgeRepositoryRequest {
                name: name.to_owned(),
                ..Default::default()
            })
            .await?;
        Ok(())
    }

    /// Removes the node `node` from the server's cluster, at once; gives how many
    /// certificates were revoked.
    ///
    /// # Errors
    ///
    /// [`AdminError`] with the server's code: `failed_precondition` if its folder holds no
    /// authority, `invalid_argument` if the node is its own or one it made no certificate
    /// for, `unavailable` if its disk failed; or that of a failure of the network.
    pub async fn remove_node(&self, node: urd_ca::NodeId) -> Result<usize, AdminError> {
        let answer = self
            .client
            .remove_node(pb::RemoveNodeRequest {
                node: node.to_string(),
                ..Default::default()
            })
            .await?
            .into_owned();
        Ok(usize::try_from(answer.revoked).unwrap_or(usize::MAX))
    }
}

impl AdminClient {
    /// Drains the store node `node` of the server's cluster: gives the epoch of the
    /// placement it drains to.
    ///
    /// # Errors
    ///
    /// [`AdminError`] with the server's code: `failed_precondition` if it runs no replica of
    /// the directory, `not_found` if the node is no member; or that of a failure of the
    /// network.
    pub async fn drain_node(&self, node: urd_ca::NodeId) -> Result<u64, AdminError> {
        let answer = self
            .client
            .drain_node(pb::DrainNodeRequest {
                node: node.to_string(),
                ..Default::default()
            })
            .await?
            .into_owned();
        Ok(answer.placement)
    }

    /// The server's cluster: its members, and each group's leader, voters, learners and
    /// lags.
    ///
    /// # Errors
    ///
    /// [`AdminError`] with the server's code: `unavailable` before its directory is open; or
    /// that of a failure of the network.
    pub async fn cluster_status(&self) -> Result<pb::ClusterStatusResponse, AdminError> {
        Ok(self
            .client
            .cluster_status(pb::ClusterStatusRequest::default())
            .await?
            .into_owned())
    }
}

/// Who did what a command asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Done {
    /// The server that holds the data folder, through its admin service.
    ByServer,
    /// The command, on the data folder: no server held it.
    OnFolder,
}

/// Why a command failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum CommandError {
    /// The name is not one.
    InvalidName(crate::InvalidRepoName),
    /// The data folder could not be used.
    Folder(FolderError),
    /// The repository could not be made.
    Create(CreateError),
    /// A server holds the folder, but wrote no address of its admin service, even after a
    /// wait.
    NoAddress {
        /// The data folder.
        dir: PathBuf,
    },
    /// The server's admin service failed.
    Admin(AdminError),
    /// The command could not mint its token for the server.
    Mint(MintError),
    /// The disk failed.
    Io(io::Error),
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(why) => write!(f, "{why}"),
            Self::Folder(error) => write!(f, "{error}"),
            Self::Create(error) => write!(f, "{error}"),
            Self::NoAddress { dir } => write!(
                f,
                "a server holds {}, but its {} file gives no address",
                dir.display(),
                folder::SERVING_FILE
            ),
            Self::Admin(error) => write!(f, "the server refused: {error}"),
            Self::Mint(error) => write!(f, "can't make a token for the server: {error}"),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for CommandError {}

/// How long a command waits for the address of a server that holds the data folder: a
/// server takes the folder's lock, binds its listeners, then writes their addresses, so a
/// command that comes in between finds the lock held and no address yet.
const SERVING_WAIT: Duration = Duration::from_secs(2);

/// How often a command looks again for that address while it waits.
const SERVING_POLL: Duration = Duration::from_millis(20);

/// The admin service of the server that holds the data folder `dir`, if one holds it, with
/// a token of a few minutes minted for it; or the folder's lock, held, if none does.
///
/// A server that holds the lock but has not written its address yet is waited for, up to
/// [`SERVING_WAIT`]; the lock is tried again meanwhile, in case the server stops.
pub(crate) async fn server_or_lock<E: Env>(
    env: &E,
    dir: &Path,
) -> Result<Result<AdminClient, urd_env::LockOf<E>>, CommandError> {
    let deadline = tokio::time::Instant::now() + SERVING_WAIT;
    loop {
        if let Some(lock) = folder::try_lock(env, dir)
            .await
            .map_err(CommandError::Folder)?
        {
            return Ok(Err(lock));
        }
        if let Some(address) = folder::read_admin(env, dir)
            .await
            .map_err(CommandError::Folder)?
        {
            let token = tokens::mint(
                env,
                dir,
                COMMAND_USER,
                &Reached::All,
                Op::Admin,
                COMMAND_TTL,
            )
            .await
            .map_err(CommandError::Mint)?;
            let client = AdminClient::new(env, &address).map_err(CommandError::Admin)?;
            return Ok(Ok(client.with_token(&token)));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(CommandError::NoAddress {
                dir: dir.to_path_buf(),
            });
        }
        tokio::time::sleep(SERVING_POLL).await;
    }
}

/// `urdd repo create`: makes the repository `name` in the data folder `dir`, through the
/// server that holds it, or on the folder if none does.
///
/// # Errors
///
/// [`CommandError`].
pub async fn create<E: Env>(env: &E, dir: &Path, name: &str) -> Result<Done, CommandError> {
    let name = RepoName::new(name).map_err(CommandError::InvalidName)?;
    match server_or_lock(env, dir).await? {
        Ok(client) => {
            client
                .create(name.as_str())
                .await
                .map_err(CommandError::Admin)?;
            Ok(Done::ByServer)
        }
        Err(lock) => {
            let wanted = name.as_str().to_owned();
            let made = making::make_locked(env, dir, &by_program(name)).await;
            drop(lock);
            made.map_err(|error| match error {
                MakeError::Folder(error) => CommandError::Folder(error),
                MakeError::Exists { .. } => {
                    CommandError::Create(CreateError::Exists { name: wanted })
                }
                error => CommandError::Create(CreateError::Failed {
                    why: error.to_string(),
                }),
            })?;
            Ok(Done::OnFolder)
        }
    }
}

/// `urdd repo list`: the names of the repositories of the data folder `dir`, from the
/// server that holds it, or from the folder if none does.
///
/// # Errors
///
/// [`CommandError`].
pub async fn list<E: Env>(env: &E, dir: &Path) -> Result<(Vec<String>, Done), CommandError> {
    match server_or_lock(env, dir).await? {
        Ok(client) => Ok((
            client.list().await.map_err(CommandError::Admin)?,
            Done::ByServer,
        )),
        Err(lock) => {
            let ready = folder::prepare(env, dir).await;
            drop(lock);
            let registry = ready.map_err(CommandError::Folder)?;
            Ok((names(&registry, None, usize::MAX).0, Done::OnFolder))
        }
    }
}

/// A repository of the trash, as `urdd repo list --trashed` gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trashed {
    /// Its name.
    pub name: String,
    /// Its id.
    pub id: String,
    /// The names it had, the newest first.
    pub old_names: Vec<String>,
    /// When it was deleted, in seconds since 1970.
    pub deleted: u64,
    /// When the server purges it, in seconds since 1970.
    pub purged: u64,
}

/// Runs `change` on the data folder `dir`, holding its lock `lock`: the folder started as
/// a server starts it, its table of repositories given to `change`; the lock freed after.
async fn on_folder<E, F, Fut>(
    env: &E,
    dir: &Path,
    lock: urd_env::LockOf<E>,
    change: F,
) -> Result<Done, CommandError>
where
    E: Env,
    F: FnOnce(Arc<Registry>) -> Fut,
    Fut: Future<Output = Result<(), LifeError>>,
{
    let ready = folder::prepare(env, dir).await;
    let changed = match ready {
        Ok(registry) => change(registry).await.map_err(life_failed),
        Err(error) => Err(CommandError::Folder(error)),
    };
    drop(lock);
    changed.map(|()| Done::OnFolder)
}

/// The failure of a command for `error`.
fn life_failed(error: LifeError) -> CommandError {
    CommandError::Admin(AdminError::from(match error {
        LifeError::NotFound => ConnectError::not_found("no such repository"),
        LifeError::Taken(id) => {
            ConnectError::already_exists(format!("another repository, {id}, holds the name"))
        }
        LifeError::Failed(why) => ConnectError::unavailable(why),
    }))
}

/// The id of the repository `name` of `registry`: live, by its name or an old name; or in
/// the trash too if `trashed`.
fn id_in(registry: &Registry, name: &str, trashed: bool) -> Result<RepoId, LifeError> {
    let trash = trashed.then(|| registry.trashed(name)).flatten();
    trash
        .or_else(|| registry.resolve(name))
        .map(|entry| entry.record.id)
        .ok_or(LifeError::NotFound)
}

/// `urdd repo rename`: renames the live repository `name` of the data folder `dir` `to`,
/// through the server that holds it, or on the folder if none does
/// (`lifecycle::rename`).
///
/// # Errors
///
/// [`CommandError`].
pub async fn rename<E: Env>(
    env: &E,
    dir: &Path,
    name: &str,
    to: &str,
) -> Result<Done, CommandError> {
    let to = RepoName::new(to).map_err(CommandError::InvalidName)?;
    match server_or_lock(env, dir).await? {
        Ok(client) => {
            client
                .rename(name, to.as_str())
                .await
                .map_err(CommandError::Admin)?;
            Ok(Done::ByServer)
        }
        Err(lock) => {
            let change = |registry: Arc<Registry>| async move {
                let id = id_in(&registry, name, false)?;
                lifecycle::rename(env, dir, &registry, id, &to)
                    .await
                    .map(drop)
            };
            on_folder(env, dir, lock, change).await
        }
    }
}

/// `urdd repo delete`: deletes the live repository `name` of the data folder `dir` to the
/// trash, through the server that holds it, or on the folder if none does
/// (`lifecycle::delete`).
///
/// # Errors
///
/// [`CommandError`].
pub async fn delete<E: Env>(env: &E, dir: &Path, name: &str) -> Result<Done, CommandError> {
    match server_or_lock(env, dir).await? {
        Ok(client) => {
            client.delete(name).await.map_err(CommandError::Admin)?;
            Ok(Done::ByServer)
        }
        Err(lock) => {
            let change = |registry: Arc<Registry>| async move {
                let id = id_in(&registry, name, false)?;
                lifecycle::delete(env, dir, &registry, id).await.map(drop)
            };
            on_folder(env, dir, lock, change).await
        }
    }
}

/// `urdd repo restore`: restores the repository `name` of the data folder `dir` from the
/// trash, through the server that holds it, or on the folder if none does
/// (`lifecycle::restore`).
///
/// # Errors
///
/// [`CommandError`].
pub async fn restore<E: Env>(env: &E, dir: &Path, name: &str) -> Result<Done, CommandError> {
    match server_or_lock(env, dir).await? {
        Ok(client) => {
            client.restore(name).await.map_err(CommandError::Admin)?;
            Ok(Done::ByServer)
        }
        Err(lock) => {
            let change = |registry: Arc<Registry>| async move {
                let id = id_in(&registry, name, true)?;
                lifecycle::restore(env, dir, &registry, id).await.map(drop)
            };
            on_folder(env, dir, lock, change).await
        }
    }
}

/// `urdd repo purge`: purges the repository `name` of the data folder `dir`, live or in
/// the trash, for good, through the server that holds it, or on the folder if none does:
/// there, the whole purge before the command returns (`lifecycle::begin_purge`, then
/// `lifecycle::finish_purge`).
///
/// # Errors
///
/// [`CommandError`].
pub async fn purge<E: Env>(env: &E, dir: &Path, name: &str) -> Result<Done, CommandError> {
    match server_or_lock(env, dir).await? {
        Ok(client) => {
            client.purge(name).await.map_err(CommandError::Admin)?;
            Ok(Done::ByServer)
        }
        Err(lock) => {
            let change = |registry: Arc<Registry>| async move {
                let id = id_in(&registry, name, true)?;
                lifecycle::begin_purge(env, dir, &registry, id).await?;
                lifecycle::finish_purge(env, dir, &registry, id).await
            };
            on_folder(env, dir, lock, change).await
        }
    }
}

/// `urdd repo list --trashed`: the repositories in the trash of the data folder `dir`, in
/// the order of names, from the server that holds it, or from the folder if none does.
///
/// # Errors
///
/// [`CommandError`].
pub async fn list_trashed<E: Env>(
    env: &E,
    dir: &Path,
) -> Result<(Vec<Trashed>, Done), CommandError> {
    match server_or_lock(env, dir).await? {
        Ok(client) => Ok((
            client.list_trashed().await.map_err(CommandError::Admin)?,
            Done::ByServer,
        )),
        Err(lock) => {
            let ready = folder::prepare(env, dir).await;
            let config = folder::read_config(env, dir).await;
            drop(lock);
            let registry = ready.map_err(CommandError::Folder)?;
            let days = config.map_err(CommandError::Folder)?.trash.days;
            let (page, _) = registry.list((None, usize::MAX), true, |_| true);
            let trashed = page
                .iter()
                .map(|entry| {
                    let repo = listed(&entry.record, days);
                    Trashed {
                        name: repo.name,
                        id: repo.id,
                        old_names: repo.old_names,
                        deleted: u64::try_from(repo.deleted).unwrap_or_default(),
                        purged: u64::try_from(repo.purged).unwrap_or_default(),
                    }
                })
                .collect();
            Ok((trashed, Done::OnFolder))
        }
    }
}

#[cfg(test)]
mod tests {
    use connectrpc::PeerAddr;

    use super::*;

    /// What the admin service answers a call from `peer`, if it knows it.
    async fn from(peer: Option<&str>) -> Result<(), ConnectError> {
        let headers = http::HeaderMap::new();
        let mut extensions = http::Extensions::new();
        if let Some(peer) = peer {
            extensions.insert(PeerAddr(peer.parse().unwrap()));
        }
        let mut head = RequestHead::new(
            "/urd.admin.v1.Admin/ListRepositories",
            &headers,
            &mut extensions,
        );
        LoopbackOnly.intercept_head(&mut head).await
    }

    #[tokio::test]
    async fn the_admin_service_answers_its_own_machine_alone() {
        for peer in [
            "127.0.0.1:5000",
            "127.8.9.10:1",
            "[::1]:5000",
            "[::ffff:127.0.0.1]:5000",
        ] {
            from(Some(peer)).await.unwrap();
        }
        for peer in [
            Some("10.0.0.5:5000"),
            Some("[::ffff:10.0.0.5]:1"),
            Some("[2001:db8::1]:1"),
            None,
        ] {
            let error = from(peer).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::PermissionDenied, "{peer:?}");
            assert_eq!(
                error.message.as_deref(),
                Some("the admin service answers only its own machine")
            );
        }
    }
}
