//! The client of the admin service.

use std::fmt;
use std::io;

use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use connectrpc::{ConnectError, ErrorCode};
use http::header::AUTHORIZATION;
use http::{HeaderValue, Uri};
use hyper_util::rt::TokioIo;
use urd_auth::Token;
use urd_env::{Env, Net as _};

use super::{MAX_PAGE, TIMEOUT, Trashed, people};
use crate::pb;
use crate::registry::{Record, Registry};
use crate::users::{Access, User, UserKey};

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
    /// The records of every repository, live and in the trash: page after page.
    ///
    /// # Errors
    ///
    /// [`AdminError`] if a call fails, or a record does not read.
    pub(crate) async fn records(&self) -> Result<Vec<Record>, AdminError> {
        let mut records = Vec::new();
        for trashed in [false, true] {
            let mut after: Option<String> = None;
            loop {
                let page = self
                    .client
                    .list_repositories(pb::ListRepositoriesRequest {
                        after: after.clone(),
                        limit: MAX_PAGE,
                        trashed,
                        ..Default::default()
                    })
                    .await?
                    .into_owned();
                let empty = page.repositories.is_empty();
                after = page.repositories.last().map(|repo| repo.name.clone());
                for repo in page.repositories {
                    records.push(Record::parse(&repo.record).map_err(|why| AdminError {
                        code: ErrorCode::DataLoss,
                        message: format!("the record of {}: {why}", repo.name),
                    })?);
                }
                if !page.more || empty {
                    break;
                }
            }
        }
        Ok(records)
    }

    /// The table of every repository, live and in the trash, as the server holds it.
    ///
    /// # Errors
    ///
    /// As [`records`](Self::records).
    pub(crate) async fn registry(&self) -> Result<Registry, AdminError> {
        let registry = Registry::default();
        registry.update(self.records().await?, Vec::new());
        Ok(registry)
    }

    /// The user `name`.
    ///
    /// # Errors
    ///
    /// [`AdminError`] with the server's code: `not_found` if there is none; or that of a
    /// failure of the network.
    pub async fn user(&self, name: &str) -> Result<User, AdminError> {
        let answer = self
            .client
            .get_user(pb::GetUserRequest {
                name: name.to_owned(),
                ..Default::default()
            })
            .await?
            .into_owned();
        people::user_answered(answer.user.as_option())
    }

    /// The names of the users, in order.
    ///
    /// # Errors
    ///
    /// [`AdminError`] if the call fails.
    pub async fn users(&self) -> Result<Vec<String>, AdminError> {
        let answer = self
            .client
            .list_users(pb::ListUsersRequest::default())
            .await?
            .into_owned();
        Ok(answer.names)
    }

    /// Makes the user `name`, as `by`.
    ///
    /// # Errors
    ///
    /// [`AdminError`] with the server's code: `already_exists`, `invalid_argument`; or that
    /// of a failure of the network.
    pub async fn add_user(&self, name: &str, by: &str) -> Result<User, AdminError> {
        let answer = self
            .client
            .add_user(pb::AddUserRequest {
                name: name.to_owned(),
                by: by.to_owned(),
                ..Default::default()
            })
            .await?
            .into_owned();
        people::user_answered(answer.user.as_option())
    }

    /// Gives the user `name` `access` on `repo`, as `by`: answered once every node holds
    /// it, when it takes rights away.
    ///
    /// # Errors
    ///
    /// [`AdminError`] with the server's code: `not_found`, `invalid_argument`; or that of a
    /// failure of the network.
    pub async fn grant_user(
        &self,
        name: &str,
        repo: &str,
        access: Access,
        by: &str,
    ) -> Result<User, AdminError> {
        let answer = self
            .client
            .grant_user(pb::GrantUserRequest {
                name: name.to_owned(),
                repository: repo.to_owned(),
                access: access.to_string(),
                by: by.to_owned(),
                ..Default::default()
            })
            .await?
            .into_owned();
        people::user_answered(answer.user.as_option())
    }

    /// Adds `key` to the user `name`.
    ///
    /// # Errors
    ///
    /// [`AdminError`] with the server's code: `not_found`, `already_exists`,
    /// `invalid_argument`; or that of a failure of the network.
    pub async fn add_user_key(&self, name: &str, key: &UserKey) -> Result<UserKey, AdminError> {
        let answer = self
            .client
            .add_user_key(pb::AddUserKeyRequest {
                name: name.to_owned(),
                key: people::key_message(key).into(),
                ..Default::default()
            })
            .await?
            .into_owned();
        people::key_answered(answer.key.as_option())
    }

    /// Removes the key of the fingerprint `fingerprint` from the user `name`, as `by`:
    /// answered once every node holds it.
    ///
    /// # Errors
    ///
    /// [`AdminError`] with the server's code: `not_found`; or that of a failure of the
    /// network.
    pub async fn remove_user_key(
        &self,
        name: &str,
        fingerprint: &str,
        by: &str,
    ) -> Result<UserKey, AdminError> {
        let answer = self
            .client
            .remove_user_key(pb::RemoveUserKeyRequest {
                name: name.to_owned(),
                fingerprint: fingerprint.to_owned(),
                by: by.to_owned(),
                ..Default::default()
            })
            .await?
            .into_owned();
        people::key_answered(answer.key.as_option())
    }

    /// Revokes the tokens of the ids `ids`, in hexadecimal, which expire at `expires`, in
    /// seconds since 1970 (0 if unknown): answered once every node refuses them. Gives how
    /// many were not revoked before.
    ///
    /// # Errors
    ///
    /// [`AdminError`] with the server's code: `invalid_argument`, `unavailable`; or that of
    /// a failure of the network.
    pub async fn revoke(&self, ids: &[String], expires: u64) -> Result<u32, AdminError> {
        let answer = self
            .client
            .revoke_tokens(pb::RevokeTokensRequest {
                ids: ids.to_vec(),
                expires,
                ..Default::default()
            })
            .await?
            .into_owned();
        Ok(answer.revoked)
    }
}

impl AdminClient {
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
