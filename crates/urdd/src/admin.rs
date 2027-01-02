//! The admin service, `urd.admin.v1.Admin`: make a repository, list them, and the rest of
//! their life; the users and the revoked tokens; remove a node of the cluster. And its
//! client, with the commands that use it or, when no server holds the folder, work on the
//! folder's directory themselves ([`crate::alone`]): on a server alone only, as the
//! registry of a node of a cluster is the cluster's.
//!
//! A call needs an admin token of every repository. The server also serves the service on a
//! listener of its own, bound to a loopback address (the configuration refuses any other),
//! and refuses a call from any peer that is not on the loopback. A command finds it at the
//! address the server wrote in the data folder ([`folder::SERVING_FILE`]), and mints its
//! own token with the folder's key.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use connectrpc::{
    ConnectError, ConnectRpcService, DeadlinePolicy, Interceptor, RequestContext, RequestHead,
    Response, ServiceRequest, ServiceResult,
};
use urd_engine::RepoApi;
use urd_env::Env;

use crate::catalog::{life_refused, not_found};
use crate::copies::ChangeError;
use crate::lifecycle::LifeError;
use crate::making::{MakeError, Making};
use crate::names::RepoName;
use crate::pb;
use crate::registry::{Record, Registry, RepoId};
use crate::repos::Repos;
use crate::users::{self, UserName, UsersError};

mod client;
mod commands;
mod people;

pub use client::{AdminClient, AdminError};
pub use commands::{
    CommandError, Done, Trashed, create, delete, list, list_trashed, purge, rename, restore, revoke,
};
pub(crate) use commands::{Reached, closed, reach, registry, roster, server_or_lock};
pub(crate) use people::users_refused;

/// The name of the service, as it appears in the path of a call.
pub const SERVICE: &str = "urd.admin.v1.Admin";

/// The most names a page of the list gives.
pub const MAX_PAGE: u32 = 1000;

/// How long the client waits for an answer.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(60);

/// Who the token a command mints for itself says holds it.
pub const COMMAND_USER: &str = "urdd";

/// How long the token a command mints for itself lasts.
const COMMAND_TTL: Duration = Duration::from_mins(5);

/// The service, over the repositories of a server, which keeps a repository in the trash
/// `trash_days` days.
pub(crate) struct Service<E: Env, A> {
    repos: Arc<Repos<E, A>>,
    env: E,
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
    let env = repos.env().clone();
    let service = Service {
        repos,
        env,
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

    async fn cluster_status(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::ClusterStatusRequest>,
    ) -> ServiceResult<pb::ClusterStatusResponse> {
        Response::ok(self.cluster.status().await?)
    }

    fn get_user(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetUserRequest>,
    ) -> impl Future<Output = ServiceResult<pb::GetUserResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let name = UserName::new(&request.name).map_err(people::refused)?;
            let user = self
                .repos
                .copies()
                .user(&name)
                .await
                .map_err(|error| ConnectError::unavailable(error.to_string()))?
                .ok_or_else(|| people::refused(UsersError::NoUser(name.as_str().to_owned())))?;
            Response::ok(pb::GetUserResponse {
                user: people::user_message(&user).into(),
                ..Default::default()
            })
        }
    }

    async fn list_users(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::ListUsersRequest>,
    ) -> ServiceResult<pb::ListUsersResponse> {
        let copies = self.repos.copies();
        copies
            .sync()
            .await
            .map_err(|error| ConnectError::unavailable(error.to_string()))?;
        Response::ok(pb::ListUsersResponse {
            names: copies.roster().names(),
            ..Default::default()
        })
    }

    fn add_user(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::AddUserRequest>,
    ) -> impl Future<Output = ServiceResult<pb::AddUserResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let by = by_or_program(&request.by);
            let user = users::add_in(self.repos.copies(), &request.name, by)
                .await
                .map_err(people::refused)?;
            Response::ok(pb::AddUserResponse {
                user: people::user_message(&user).into(),
                ..Default::default()
            })
        }
    }

    fn grant_user(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GrantUserRequest>,
    ) -> impl Future<Output = ServiceResult<pb::GrantUserResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let access: users::Access = request.access.parse().map_err(people::refused)?;
            let by = by_or_program(&request.by);
            let copies = self.repos.copies();
            let user = users::grant_in(copies, &request.name, &request.repository, access, by)
                .await
                .map_err(people::refused)?;
            Response::ok(pb::GrantUserResponse {
                user: people::user_message(&user).into(),
                ..Default::default()
            })
        }
    }

    fn add_user_key(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::AddUserKeyRequest>,
    ) -> impl Future<Output = ServiceResult<pb::AddUserKeyResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let sent = request
                .key
                .as_option()
                .ok_or_else(|| ConnectError::invalid_argument("the call gives no key"))?;
            let mut key = people::key_of(sent).map_err(ConnectError::invalid_argument)?;
            if key.added_by.is_empty() {
                users::PROGRAM.clone_into(&mut key.added_by);
            }
            if key.added == 0 {
                key.added = users::seconds(&self.env);
            }
            let added = users::add_key_in(self.repos.copies(), &request.name, key)
                .await
                .map_err(people::refused)?;
            Response::ok(pb::AddUserKeyResponse {
                key: people::key_message(&added).into(),
                ..Default::default()
            })
        }
    }

    fn remove_user_key(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::RemoveUserKeyRequest>,
    ) -> impl Future<Output = ServiceResult<pb::RemoveUserKeyResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let by = by_or_program(&request.by);
            let copies = self.repos.copies();
            let removed = users::remove_key_in(copies, &request.name, &request.fingerprint, by)
                .await
                .map_err(people::refused)?;
            Response::ok(pb::RemoveUserKeyResponse {
                key: people::key_message(&removed).into(),
                ..Default::default()
            })
        }
    }

    fn revoke_tokens(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::RevokeTokensRequest>,
    ) -> impl Future<Output = ServiceResult<pb::RevokeTokensResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let ids = people::revoked_ids(&request.ids)?;
            let revoked = people::revoke(self.repos.copies(), &ids, request.expires)
                .await
                .map_err(|error| match error {
                    ChangeError::Refused(never) => match never {},
                    ChangeError::Failed(why) => ConnectError::unavailable(why),
                })?;
            tracing::info!(target: "urdd::tokens", ids = ?request.ids, revoked, "revoked tokens");
            Response::ok(pb::RevokeTokensResponse {
                revoked,
                ..Default::default()
            })
        }
    }
}

/// Who a call of the service says it acts for: `by`, or the program if it says none.
fn by_or_program(by: &str) -> &str {
    if by.is_empty() { users::PROGRAM } else { by }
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
        record: record.to_toml(),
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

#[cfg(test)]
mod tests {
    use connectrpc::{ErrorCode, PeerAddr};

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
