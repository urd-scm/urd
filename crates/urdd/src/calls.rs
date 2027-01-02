//! The calls in flight, wherever they run.
//!
//! A connection runs its calls as hyper does: those of HTTP/1.1 on the connection's task,
//! those of HTTP/2 each on a task of its own, which outlives its connection until it next
//! runs. So the connections don't tell the stop which calls still run: [`Tracked`] counts
//! each call in [`Calls`], from its start to the end of its answer's body, wherever it runs.
//! The stop waits for the count to reach zero; past its time limit it cuts every call left,
//! which ends at its next wait, its answer `unavailable` or its body broken, and waits for
//! the count again.

use std::convert::Infallible;
use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body::{Body, Frame, SizeHint};
use tokio::sync::{Notify, Semaphore};
use tower::ServiceExt as _;

use crate::log::LoggedBody;

/// The calls in flight of a server: see the [module documentation](self).
pub(crate) struct Calls {
    /// How many run.
    live: Mutex<usize>,
    /// Told each time the count reaches zero.
    ended: Notify,
    /// Closed at the cut, when every call ends: it never gives a permit.
    cut: Arc<Semaphore>,
}

impl Calls {
    /// No call yet.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            live: Mutex::new(0),
            ended: Notify::new(),
            cut: Arc::new(Semaphore::new(0)),
        })
    }

    fn live(&self) -> MutexGuard<'_, usize> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How many calls run.
    pub(crate) fn len(&self) -> usize {
        *self.live()
    }

    /// A call that starts: counted until dropped.
    fn enter(self: &Arc<Self>) -> InCall {
        *self.live() += 1;
        InCall(Arc::clone(self))
    }

    /// Returns once no call runs.
    pub(crate) async fn ended(&self) {
        loop {
            let mut ended = pin!(self.ended.notified());
            // Registered before the look, so that no end after it is missed.
            ended.as_mut().enable();
            if *self.live() == 0 {
                return;
            }
            ended.await;
        }
    }

    /// Cuts every call that runs, and every one that starts after: each ends at its next
    /// wait.
    pub(crate) fn cut(&self) {
        self.cut.close();
    }

    /// Whether the calls are cut.
    fn is_cut(&self) -> bool {
        self.cut.is_closed()
    }

    /// Resolves once the calls are cut.
    async fn cut_now(&self) {
        // Never a permit: this returns once the semaphore is closed.
        drop(self.cut.acquire().await);
    }
}

/// A call in flight, counted until dropped.
struct InCall(Arc<Calls>);

impl Drop for InCall {
    fn drop(&mut self) {
        let mut live = self.0.live();
        *live -= 1;
        if *live == 0 {
            self.0.ended.notify_waiters();
        }
    }
}

/// The HTTP service `inner`, its every call counted in [`Calls`] and cut at their cut.
#[derive(Clone)]
pub(crate) struct Tracked<S> {
    inner: S,
    calls: Arc<Calls>,
}

impl<S> Tracked<S> {
    pub(crate) fn new(inner: S, calls: Arc<Calls>) -> Self {
        Self { inner, calls }
    }
}

impl<S, B> tower::Service<Request<B>> for Tracked<S>
where
    S: tower::Service<Request<B>, Response = Response<LoggedBody>, Error = Infallible>
        + Clone
        + Send
        + 'static,
    S::Future: Send,
    B: Send + 'static,
{
    type Response = Response<TrackedBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        let call = self.calls.enter();
        let inner = self.inner.clone();
        Box::pin(async move {
            let answer = tokio::select! {
                biased;
                () = call.0.cut_now() => {
                    let mut answer = Response::new(None);
                    *answer.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
                    answer
                }
                Ok(answer) = inner.oneshot(request) => answer.map(Some),
            };
            Ok(answer.map(|inner| TrackedBody { inner, call }))
        })
    }
}

/// An answer's body, which counts its call until it ends, and breaks at the cut: at its next
/// poll, which the cut of its connection brings.
pub(crate) struct TrackedBody {
    /// `None` for the answer of a call cut, or once the body broke.
    inner: Option<LoggedBody>,
    call: InCall,
}

impl Body for TrackedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        if self.inner.is_some() && self.call.0.is_cut() {
            self.inner = None;
            return Poll::Ready(Some(Err(axum::Error::new("the server stopped"))));
        }
        match &mut self.inner {
            Some(inner) => Pin::new(inner).poll_frame(cx),
            None => Poll::Ready(None),
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.as_ref().is_none_or(Body::is_end_stream)
    }

    fn size_hint(&self) -> SizeHint {
        self.inner
            .as_ref()
            .map_or_else(|| SizeHint::with_exact(0), Body::size_hint)
    }
}
