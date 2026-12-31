//! The daemon's own service, `urd.node.v1.Workspaces`: the virtual working copies it mounts,
//! asked of it by its user, on the loopback, at [`CONTROL_PATH`]. A call carries the
//! daemon's secret, as every call to it does, and names no server.
//!
//! [`Control`] is its client. The daemon serves it on Linux, where it mounts; elsewhere a
//! call fails, as a call of a service a server doesn't serve.

#[cfg(target_os = "linux")]
use connectrpc::{ConnectError, Interceptor, RequestHead};
use http::HeaderValue;
use urd_engine::Error;
use urd_env::Env;
use urd_proto::node::v1 as pn;
use urd_rpc::{InvalidUrl, RemoteClient};

#[cfg(target_os = "linux")]
use crate::place::Secret;
use crate::place::{Found, SECRET_HEADER};

/// The first component of the path of each call of the daemon's own service, where a
/// call of a repository names the repository: a name no server gives a repository, as it
/// starts with `~`.
pub const CONTROL_PATH: &str = "~node";

/// The client of a daemon's own service.
#[derive(Clone, Debug)]
pub struct Control {
    client: RemoteClient,
}

/// The client of the own service of the daemon `found`.
///
/// # Errors
///
/// [`InvalidUrl`] if its secret can't be a header's value.
pub fn control<E: Env>(env: &E, found: &Found) -> Result<Control, InvalidUrl> {
    let url = format!("http://127.0.0.1:{}/{CONTROL_PATH}", found.port);
    let client = RemoteClient::new(env, &url)?;
    let mut secret =
        HeaderValue::try_from(found.secret.as_str().to_owned()).map_err(|_| InvalidUrl {
            url: url.clone(),
            why: "the daemon's secret is no header's value",
        })?;
    secret.set_sensitive(true);
    Ok(Control {
        client: client.with_headers(move |headers| {
            headers.insert(SECRET_HEADER, secret.clone());
        }),
    })
}

impl Control {
    /// Mounts a working copy as `request` says, and gives it.
    ///
    /// # Errors
    ///
    /// The daemon's refusal, or the failure of the call.
    pub async fn mount(&self, request: pn::MountRequest) -> Result<pn::Workspace, Error> {
        let answer = self
            .client
            .call_with(|connection, config, options| async move {
                pn::WorkspacesClient::new(connection, config)
                    .mount_with_options(request, options)
                    .await
            })
            .await?;
        let answer = answer.into_owned();
        answer
            .workspace
            .into_option()
            .ok_or_else(|| missing("the working copy mounted"))
    }

    /// Unmounts and forgets a working copy as `request` says: whether a program still used
    /// it, which leaves it mounted until the last lets go.
    ///
    /// # Errors
    ///
    /// The daemon's refusal (as for a working copy with changes not discarded), or the
    /// failure of the call.
    pub async fn unmount(&self, request: pn::UnmountRequest) -> Result<bool, Error> {
        let answer = self
            .client
            .call_with(|connection, config, options| async move {
                pn::WorkspacesClient::new(connection, config)
                    .unmount_with_options(request, options)
                    .await
            })
            .await?;
        Ok(answer.into_owned().lazily)
    }

    /// The status of the working copy `workspace`: every file that differs from its
    /// changeset's, or those that changed since the token `since`.
    ///
    /// # Errors
    ///
    /// The daemon's refusal, or the failure of the call.
    pub async fn status(
        &self,
        workspace: &str,
        since: Option<&str>,
    ) -> Result<pn::StatusResponse, Error> {
        let request = pn::StatusRequest {
            workspace: workspace.to_owned(),
            since: since.unwrap_or_default().to_owned(),
            ..Default::default()
        };
        let answer = self
            .client
            .call_with(|connection, config, options| async move {
                pn::WorkspacesClient::new(connection, config)
                    .status_with_options(request, options)
                    .await
            })
            .await?;
        Ok(answer.into_owned())
    }

    /// [`status`](Self::status), read where it came by `read`, which is given the answer
    /// as a view of its message: nothing of it copied but what `read` takes, for an answer
    /// that lists many conflicts.
    ///
    /// # Errors
    ///
    /// The daemon's refusal, or the failure of the call.
    pub async fn read_status<T>(
        &self,
        workspace: &str,
        since: Option<&str>,
        read: impl FnOnce(&pn::__buffa::view::StatusResponseView<'_>) -> T,
    ) -> Result<T, Error> {
        let request = pn::StatusRequest {
            workspace: workspace.to_owned(),
            since: since.unwrap_or_default().to_owned(),
            ..Default::default()
        };
        let answer = self
            .client
            .call_with(|connection, config, options| async move {
                pn::WorkspacesClient::new(connection, config)
                    .status_with_options(request, options)
                    .await
            })
            .await?;
        Ok(read(answer.view()))
    }

    /// Records the changes of a working copy as `request` says, as a changeset on its
    /// server, and moves it onto it.
    ///
    /// # Errors
    ///
    /// The server's refusal, as its own error (as `Moved` when another moved the
    /// workspace), or the failure of the call. A refusal of the daemon's own is in the
    /// answer.
    pub async fn commit(&self, request: pn::CommitRequest) -> Result<pn::CommitResponse, Error> {
        let answer = self
            .client
            .call_with(|connection, config, options| async move {
                pn::WorkspacesClient::new(connection, config)
                    .commit_with_options(request, options)
                    .await
            })
            .await?;
        Ok(answer.into_owned())
    }

    /// Moves a working copy to a changeset as `request` says, merging its changes into it.
    ///
    /// # Errors
    ///
    /// The failure of the call. A refusal of the daemon's own is in the answer.
    pub async fn move_to(&self, request: pn::MoveRequest) -> Result<pn::MoveResponse, Error> {
        let answer = self
            .client
            .call_with(|connection, config, options| async move {
                pn::WorkspacesClient::new(connection, config)
                    .move_with_options(request, options)
                    .await
            })
            .await?;
        Ok(answer.into_owned())
    }

    /// Redirects a path of a working copy as `request` says: its mount shows a symbolic link
    /// there, to a folder of the daemon's on the local disk.
    ///
    /// # Errors
    ///
    /// The failure of the call. A refusal of the daemon's own is in the answer.
    pub async fn redirect(
        &self,
        request: pn::RedirectRequest,
    ) -> Result<pn::RedirectResponse, Error> {
        let answer = self
            .client
            .call_with(|connection, config, options| async move {
                pn::WorkspacesClient::new(connection, config)
                    .redirect_with_options(request, options)
                    .await
            })
            .await?;
        Ok(answer.into_owned())
    }

    /// Stops redirecting a path of a working copy as `request` says.
    ///
    /// # Errors
    ///
    /// The failure of the call. A refusal of the daemon's own is in the answer.
    pub async fn unredirect(
        &self,
        request: pn::UnredirectRequest,
    ) -> Result<pn::UnredirectResponse, Error> {
        let answer = self
            .client
            .call_with(|connection, config, options| async move {
                pn::WorkspacesClient::new(connection, config)
                    .unredirect_with_options(request, options)
                    .await
            })
            .await?;
        Ok(answer.into_owned())
    }

    /// Settles conflicts the head of a working copy holds, as `request` says: what each path
    /// takes amended into the changeset that holds its conflict, the working copy moved onto
    /// the new head.
    ///
    /// # Errors
    ///
    /// The failure of the call. A refusal of the daemon's own is in the answer.
    pub async fn resolve(&self, request: pn::ResolveRequest) -> Result<pn::ResolveResponse, Error> {
        let answer = self
            .client
            .call_with(|connection, config, options| async move {
                pn::WorkspacesClient::new(connection, config)
                    .resolve_with_options(request, options)
                    .await
            })
            .await?;
        Ok(answer.into_owned())
    }

    /// Every working copy of the daemon.
    ///
    /// # Errors
    ///
    /// The failure of the call.
    pub async fn list(&self) -> Result<Vec<pn::Workspace>, Error> {
        Ok(self.listing().await?.workspaces)
    }

    /// Every working copy of the daemon, and why the merges of their moves go without
    /// their syntax step, if they do.
    ///
    /// # Errors
    ///
    /// The failure of the call.
    pub async fn listing(&self) -> Result<pn::ListResponse, Error> {
        let answer = self
            .client
            .call_with(|connection, config, options| async move {
                pn::WorkspacesClient::new(connection, config)
                    .list_with_options(pn::ListRequest::default(), options)
                    .await
            })
            .await?;
        Ok(answer.into_owned())
    }
}

/// The failure of an answer that lacks `what`.
fn missing(what: &str) -> Error {
    Error::Transport(urd_engine::Transport {
        kind: urd_engine::TransportKind::Malformed,
        detail: format!("the daemon's answer lacks {what}"),
    })
}

/// The interceptor of the daemon's own service: a call that doesn't carry the daemon's
/// secret is refused before anything is read. Only the mounts, on Linux, serve this service.
#[cfg(target_os = "linux")]
pub(crate) struct SecretGate {
    pub(crate) secret: Secret,
}

#[cfg(target_os = "linux")]
#[connectrpc::async_trait]
impl Interceptor for SecretGate {
    async fn intercept_head(&self, head: &mut RequestHead<'_>) -> Result<(), ConnectError> {
        let given = head
            .header(SECRET_HEADER)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if self.secret.matches(given.as_bytes()) {
            Ok(())
        } else {
            Err(ConnectError::unauthenticated(format!(
                "the call does not carry the daemon's secret in its header {SECRET_HEADER}"
            )))
        }
    }
}
