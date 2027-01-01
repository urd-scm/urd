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
use http::{HeaderName, HeaderValue, Request, Response};
use tower::ServiceExt as _;
use urd_auth::ID_PREFIX;

use crate::log::CallName;
use crate::registry::Registry;

/// The header of an answer to a call that gave an old name of its repository: the name it
/// has now.
pub const MOVED_TO: HeaderName = HeaderName::from_static("urd-moved-to");

/// The HTTP service `inner`, the repository of each of its calls found first.
#[derive(Clone)]
pub(crate) struct Finding<S> {
    inner: S,
    registry: Arc<Registry>,
}

impl<S> Finding<S> {
    /// `inner`, the repositories of its calls found in `registry`.
    pub(crate) fn new(inner: S, registry: Arc<Registry>) -> Self {
        Self { inner, registry }
    }
}

/// The key the resolver of the server finds the repository of the id `id` by.
pub(crate) fn key(id: impl std::fmt::Display) -> String {
    format!("{ID_PREFIX}{id}")
}

/// Finds the repository of the call `request`, whose name the log left in its extensions,
/// and leaves it there; gives its name now if the call gave an old one.
fn find<B>(registry: &Registry, request: &mut Request<B>) -> Option<String> {
    let asked = request.extensions().get::<CallName>()?.repo.clone();
    if asked.is_empty() {
        return None;
    }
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
        // The guard marks a call it lets through: only one that gave an old name asks.
        let moved = find(&self.registry, &mut request).map(|now| {
            let passed = urd_rpc::Passed::default();
            request.extensions_mut().insert(passed.clone());
            (now, passed)
        });
        let inner = self.inner.clone();
        Box::pin(async move {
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
