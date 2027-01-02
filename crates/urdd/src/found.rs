//! The repository of each call, found once by the name the call gives: before the token is
//! checked, so that the check, the opening and every handler of the call reach one
//! repository, by its id, even if its name changes meanwhile.
//!
//! A call may give a repository's name or one of its old names ([`Registry::resolve`]); a
//! repository in the trash, being made or being purged is not found, and the call goes on
//! as for a name the server does not hold, which the opening refuses with its `not_found`.
//! What was found goes into the call's extensions as a [`urd_rpc::Found`]: the key the
//! server's resolver finds the repository by, `id:<id>`, and its id, which the guard checks
//! the token against beside the name ([`urd_auth::Target::Known`]).
//!
//! The names are those of the server's copy of the registry ([`crate::copies`]): a name
//! the copy does not hold is looked up again once the copy was read again from the
//! directory, so that a repository made through another node is found at the next call.
//! And a call is answered only from a copy known current: [`Ready`] refuses it, as
//! `unavailable`, while the copy lags past its lease. A refusal of the guard is given only
//! from a copy read again ([`Synced`]).
//!
//! **A call that gave an old name** is answered with the header [`MOVED_TO`], the name the
//! repository has now, if the guard let the call through ([`urd_rpc::Passed`]): its token
//! reads the repository, or the repository is public and the call reads it. A client tells
//! its user where the repository moved, once. Every other caller gets the answer to a name
//! the server does not hold, headers and all: the name a repository has now is told only to
//! those who may read it.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use connectrpc::{ConnectError, Interceptor, RequestHead};
use http::{HeaderName, HeaderValue, Request, Response};
use tower::ServiceExt as _;
use urd_auth::ID_PREFIX;

use crate::copies::{Copies, refuses};
use crate::log::CallName;
use crate::registry::Registry;

/// The header of an answer to a call that gave an old name of its repository: the name it
/// has now.
pub const MOVED_TO: HeaderName = HeaderName::from_static("urd-moved-to");

/// The HTTP service `inner`, the repository of each of its calls found first.
#[derive(Clone)]
pub(crate) struct Finding<S> {
    inner: S,
    copies: Arc<Copies>,
}

impl<S> Finding<S> {
    /// `inner`, the repositories of its calls found in the registry of `copies`.
    pub(crate) fn new(inner: S, copies: Arc<Copies>) -> Self {
        Self { inner, copies }
    }
}

/// The key the resolver of the server finds the repository of the id `id` by.
pub(crate) fn key(id: impl std::fmt::Display) -> String {
    format!("{ID_PREFIX}{id}")
}

/// Finds the repository of the call `request`, whose name the log left in its extensions,
/// and leaves it there; gives its name now if the call gave an old one.
fn find<B>(registry: &Registry, request: &mut Request<B>) -> Option<String> {
    let asked = asked(request)?;
    let entry = registry.resolve(&asked)?;
    let id = entry.record.id;
    request.extensions_mut().insert(urd_rpc::Found {
        key: key(id),
        id: id.to_string(),
    });
    let now = entry.record.name.as_str();
    (now != asked).then(|| now.to_owned())
}

impl<S> tower::Service<Request<Body>> for Finding<S>
where
    S: tower::Service<Request<Body>, Response = Response<Body>, Error = Infallible>
        + Clone
        + Send
        + 'static,
    S::Future: Send,
{
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response<Body>, Infallible>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, mut request: Request<Body>) -> Self::Future {
        let (inner, copies) = (self.inner.clone(), Arc::clone(&self.copies));
        Box::pin(async move {
            // A name the copy does not hold, looked up again once it was read again; a
            // copy that lags is left to `Ready`, which refuses the call.
            let current = copies.is_current();
            let mut found = if current {
                find(copies.registry(), &mut request)
            } else {
                None
            };
            let missing = request.extensions().get::<urd_rpc::Found>().is_none();
            if missing && asked(&request).is_some() {
                let read = if current {
                    copies.sync().await
                } else {
                    copies.ready().await
                };
                if read.is_ok() {
                    found = find(copies.registry(), &mut request);
                }
            }
            // The guard marks a call it lets through: only one that gave an old name asks.
            let moved = found.map(|now| {
                let passed = urd_rpc::Passed::default();
                request.extensions_mut().insert(passed.clone());
                (now, passed)
            });
            let Ok(mut response) = inner.oneshot(request).await;
            if let Some((now, passed)) = moved
                && passed.is_set()
                && let Ok(value) = HeaderValue::from_str(&now)
            {
                response.headers_mut().insert(MOVED_TO, value);
            }
            Ok(response)
        })
    }
}

/// The name of the repository the call `request` gives, if it gives one.
fn asked<B>(request: &Request<B>) -> Option<String> {
    let asked = &request.extensions().get::<CallName>()?.repo;
    (!asked.is_empty()).then(|| asked.clone())
}

/// The interceptor that refuses a call, as `unavailable`, while the server's copy of the
/// registry lags the directory past its lease and can't catch up in time (see
/// [`crate::copies`]).
pub(crate) struct Ready(pub(crate) Arc<Copies>);

#[connectrpc::async_trait]
impl Interceptor for Ready {
    async fn intercept_head(&self, _: &mut RequestHead<'_>) -> Result<(), ConnectError> {
        self.0.ready().await.map_err(|error| {
            ConnectError::unavailable(format!(
                "this server's copy of the registry is behind the cluster's: {error}"
            ))
        })
    }
}

/// The interceptor `inner`, a guard, whose refusal is given only once the copy of the
/// registry was read again from the directory: refused from a copy that lagged, a call is
/// checked again.
pub(crate) struct Synced<I> {
    inner: I,
    copies: Arc<Copies>,
}

impl<I> Synced<I> {
    /// The guard `inner`, checked again after a read of `copies` when it refuses.
    pub(crate) fn new(inner: I, copies: Arc<Copies>) -> Self {
        Self { inner, copies }
    }
}

#[connectrpc::async_trait]
impl<I: Interceptor> Interceptor for Synced<I> {
    async fn intercept_head(&self, head: &mut RequestHead<'_>) -> Result<(), ConnectError> {
        match self.inner.intercept_head(head).await {
            Err(error) if refuses(&error) => {
                self.copies
                    .sync()
                    .await
                    .map_err(|error| ConnectError::unavailable(error.to_string()))?;
                self.inner.intercept_head(head).await
            }
            checked => checked,
        }
    }
}
