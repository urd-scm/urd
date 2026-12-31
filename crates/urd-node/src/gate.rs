//! The gate of the daemon: each call carries its secret, or is refused before anything is
//! read; it names the server the daemon stands in for, whose cache is opened; and its token,
//! if any, is kept for the calls upstream.

use std::fmt;
use std::sync::Arc;

use connectrpc::{ConnectError, Interceptor, RequestContext, RequestHead};
use http::Uri;
use http::header::AUTHORIZATION;
use urd_auth::Token;
use urd_engine::WorkspaceName;
use urd_env::Env;
use urd_rpc::RemoteClient;

use crate::Shared;
use crate::origin::Origin;
use crate::place::{SECRET_HEADER, UPSTREAM_HEADER};
use crate::trust::{self, TokenKey};

/// The interceptor that lets a call in, or refuses it.
pub(crate) struct Gate<E: Env> {
    pub(crate) shared: Arc<Shared<E>>,
}

/// Who a call is from, as the gate let it in: the server it is for, its token, and the
/// workspace it is made in.
pub(crate) struct Caller<E: Env> {
    /// The server, its cache and its watches.
    pub(crate) origin: Arc<Origin<E>>,
    /// The token the call carried, sent on with every call upstream.
    pub(crate) token: Option<Token>,
    /// The workspace the call is made in, as its header named it
    /// ([`urd_rpc::WORKSPACE_HEADER`]): sent on with every call upstream, so that the server
    /// reads and writes the workspace's bubble for it.
    pub(crate) workspace: Option<WorkspaceName>,
}

impl<E: Env> Clone for Caller<E> {
    fn clone(&self) -> Self {
        Self {
            origin: Arc::clone(&self.origin),
            token: self.token.clone(),
            workspace: self.workspace.clone(),
        }
    }
}

impl<E: Env> fmt::Debug for Caller<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Caller")
            .field("origin", &self.origin.name)
            .finish_non_exhaustive()
    }
}

impl<E: Env> Caller<E> {
    /// The caller of the call `ctx`, as the gate let it in.
    pub(crate) fn of(ctx: &RequestContext) -> Result<Self, ConnectError> {
        Self::from_extensions(ctx.extensions())
    }

    /// The caller of a call whose request carries `extensions`.
    pub(crate) fn from_extensions(extensions: &http::Extensions) -> Result<Self, ConnectError> {
        extensions
            .get::<Self>()
            .cloned()
            .ok_or_else(|| ConnectError::unauthenticated("the call did not pass the gate"))
    }

    /// The key of its token, for the trust of the daemon.
    pub(crate) fn key(&self) -> TokenKey {
        trust::key(self.token.as_ref())
    }

    /// The client of the repository `repo` on the server, with the caller's token, in the
    /// caller's workspace.
    pub(crate) fn client(&self, repo: &str) -> Result<RemoteClient, ConnectError> {
        self.origin
            .client_in(repo, self.token.as_ref(), self.workspace.as_ref())
    }
}

#[connectrpc::async_trait]
impl<E: Env> Interceptor for Gate<E> {
    async fn intercept_head(&self, head: &mut RequestHead<'_>) -> Result<(), ConnectError> {
        let given = head
            .header(SECRET_HEADER)
            .map_or(&[][..], http::HeaderValue::as_bytes);
        if !self.shared.secret.matches(given) {
            return Err(ConnectError::unauthenticated(format!(
                "the call does not carry the daemon's secret in its header {SECRET_HEADER}"
            )));
        }
        let upstream = head
            .header(UPSTREAM_HEADER)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let Some(origin) = origin(upstream) else {
            return Err(ConnectError::invalid_argument(format!(
                "the call names no server in its header {UPSTREAM_HEADER}: give its origin, \
                 as https://host or http://host:port"
            )));
        };
        let token = match bearer(head) {
            None => None,
            Some(text) => Some(text.parse::<Token>().map_err(|_| {
                ConnectError::unauthenticated("the call's token is not one: it is malformed")
            })?),
        };
        let origin = self
            .shared
            .origins
            .open(&origin)
            .await
            .map_err(ConnectError::unavailable)?;
        let workspace = head
            .header(urd_rpc::WORKSPACE_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(|name| WorkspaceName::new(name).ok());
        head.extensions_mut().insert(Caller::<E> {
            origin,
            token,
            workspace,
        });
        Ok(())
    }
}

/// The token of the header `Authorization: Bearer <token>` of `head`, if it has one.
fn bearer<'a>(head: &RequestHead<'a>) -> Option<&'a str> {
    let value = head.header(AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// The origin `text` names, written one way: `http` or `https`, the host in small letters,
/// the port unless it is the scheme's own; `None` unless `text` is an origin alone, with no
/// path past `/`, no query and no user.
pub(crate) fn origin(text: &str) -> Option<String> {
    let uri: Uri = text.parse().ok()?;
    if !matches!(uri.path(), "" | "/") || uri.query().is_some() {
        return None;
    }
    origin_of(&uri)
}

/// The origin of the URL `uri`, written as [`origin`] writes it.
fn origin_of(uri: &Uri) -> Option<String> {
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let default = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let authority = uri.authority()?;
    if authority.as_str().contains('@') {
        return None;
    }
    let host = authority.host().to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some(match authority.port_u16() {
        Some(port) if port != default => format!("{scheme}://{host}:{port}"),
        _ => format!("{scheme}://{host}"),
    })
}

/// The origin of the server and the name of the repository of the URL `url`, as
/// `https://host/mono`; `None` if it names no repository of a server.
pub(crate) fn split_url(url: &str) -> Option<(String, String)> {
    let uri: Uri = url.trim_end_matches('/').parse().ok()?;
    if uri.query().is_some() {
        return None;
    }
    let repo = uri.path().trim_matches('/');
    if repo.is_empty() {
        return None;
    }
    Some((origin_of(&uri)?, repo.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_origin_is_written_one_way_and_nothing_else_is_one() {
        for (text, written) in [
            ("https://Forge.Example", "https://forge.example"),
            ("https://forge.example:443", "https://forge.example"),
            ("https://forge.example:8443/", "https://forge.example:8443"),
            ("HTTP://forge.example:80", "http://forge.example"),
            ("http://127.0.0.1:7700", "http://127.0.0.1:7700"),
            ("http://[::1]:7700", "http://[::1]:7700"),
        ] {
            assert_eq!(origin(text).as_deref(), Some(written), "{text}");
        }
        for text in [
            "",
            "not a url",
            "ftp://host",
            "http://",
            "http://host/path",
            "http://host?query",
            "http://user@host",
            "host:7700",
            "/mono",
        ] {
            assert_eq!(origin(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_url_of_a_repository_splits_into_its_origin_and_its_name() {
        assert_eq!(
            split_url("https://Forge.Example:443/team/mono/"),
            Some(("https://forge.example".to_owned(), "team/mono".to_owned()))
        );
        assert_eq!(
            split_url("http://127.0.0.1:7700/mono"),
            Some(("http://127.0.0.1:7700".to_owned(), "mono".to_owned()))
        );
        for url in [
            "https://forge.example",
            "https://forge.example/",
            "x",
            "https://h/m?q",
        ] {
            assert_eq!(split_url(url), None, "{url}");
        }
    }
}
