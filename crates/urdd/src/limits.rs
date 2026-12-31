//! The limits of calls: how many are in flight, in all and on each connection, and how many
//! bytes of requests are being read.
//!
//! Each is a semaphore, and a call takes its permits before its body is read
//! ([`Admission`], the first interceptor of each service), trying once: a call past a limit
//! is refused at once with `resource_exhausted`, in its protocol, never queued. The permits
//! go with the call, in the extensions of its request, and come back when it ends, cut or
//! not. So memory stays bounded however many large calls come: a request counts for the
//! length it declares, up to the most a server reads of one ([`MAX_MESSAGE_BYTES`]), and
//! none is read past that.
//!
//! A request that declares no length, as a body sent in chunks does, counts for the bytes
//! of it read so far: [`Metered`] takes their permits as they come, trying once each time,
//! and a call whose body passes the limit is refused with `resource_exhausted`, as the rest
//! are. Its permits too go with the call, and come back when it ends.
//!
//! **Calls with no token** are counted by the address they come from too: a read of a
//! public repository needs none, and one address must not take the server's calls with
//! such reads. Past [`Limits::calls_without_token_per_address`] in flight from one address,
//! a call with no token is refused with `resource_exhausted`, as the others are; a call
//! with a token never counts there.
//!
//! The time limit of a call is the service's own (see
//! [`ServiceOptions`](urd_rpc::ServiceOptions)).

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::error::Error as StdError;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use bytes::Bytes;
use connectrpc::{ConnectError, Interceptor, RequestHead};
use http::header::{AUTHORIZATION, CONTENT_LENGTH};
use http::{HeaderMap, Request, Response};
use http_body::{Body, Frame, SizeHint};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use urd_rpc::MAX_MESSAGE_BYTES;

use crate::config::Limits;

/// The calls one connection may have in flight, as the extensions of its requests carry
/// them.
#[derive(Clone)]
pub(crate) struct ConnectionSlots(pub(crate) Arc<Semaphore>);

/// The permits of a call, held until it ends.
struct Admitted {
    _call: OwnedSemaphorePermit,
    _connection: Option<OwnedSemaphorePermit>,
    /// None for a request that declares no length, whose bytes are metered as they come.
    _bytes: Option<OwnedSemaphorePermit>,
    /// Its place among the calls with no token of its address, if it has none.
    _without_token: Option<WithoutToken>,
}

/// The calls with no token in flight, by the address they come from: an address is here
/// while it has one.
struct ByAddress {
    most: u32,
    calls: Mutex<BTreeMap<IpAddr, u32>>,
}

impl ByAddress {
    /// A place for a call with no token from `address`, if it has fewer than the most.
    fn take(self: &Arc<Self>, address: IpAddr) -> Option<WithoutToken> {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        let count = calls.get(&address).copied().unwrap_or(0);
        if count >= self.most {
            return None;
        }
        calls.insert(address, count + 1);
        Some(WithoutToken {
            by_address: Arc::clone(self),
            address,
        })
    }
}

/// The place of a call with no token among those of its address, given back when it ends.
struct WithoutToken {
    by_address: Arc<ByAddress>,
    address: IpAddr,
}

impl Drop for WithoutToken {
    fn drop(&mut self) {
        let mut calls = self
            .by_address
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = calls.get_mut(&self.address) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                calls.remove(&self.address);
            }
        }
    }
}

/// The unit of the semaphore of bytes: a KiB, so that a count of permits fits a `u32`.
const UNIT: u64 = 1024;

/// The bytes of requests being read, in all: permits of [`UNIT`]s.
#[derive(Clone)]
pub(crate) struct Budget {
    bytes: Arc<Semaphore>,
    /// The permits of `bytes`, in [`UNIT`]s.
    units: u64,
}

/// The interceptor that takes the permits of each call, or refuses it.
pub(crate) struct Admission {
    calls: Arc<Semaphore>,
    calls_max: u32,
    budget: Budget,
    without_token: Arc<ByAddress>,
}

impl Admission {
    /// The admission of calls within `limits`.
    pub(crate) fn new(limits: &Limits) -> Self {
        let units = limits.request_bytes.div_ceil(UNIT).max(1);
        Self {
            calls: Arc::new(Semaphore::new(limits.calls as usize)),
            calls_max: limits.calls,
            budget: Budget {
                bytes: Arc::new(Semaphore::new(
                    usize::try_from(units).unwrap_or(Semaphore::MAX_PERMITS),
                )),
                units,
            },
            without_token: Arc::new(ByAddress {
                most: limits.calls_without_token_per_address,
                calls: Mutex::new(BTreeMap::new()),
            }),
        }
    }

    /// The bytes of requests being read, which [`Metered`] takes from as well.
    pub(crate) fn budget(&self) -> Budget {
        self.budget.clone()
    }
}

/// The length the headers `headers` declare of their body, if they declare one that reads.
fn declared(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
}

#[connectrpc::async_trait]
impl Interceptor for Admission {
    async fn intercept_head(&self, head: &mut RequestHead<'_>) -> Result<(), ConnectError> {
        let call = Arc::clone(&self.calls).try_acquire_owned().map_err(|_| {
            ConnectError::resource_exhausted(format!(
                "the server has {} calls in flight, its most: try again later",
                self.calls_max
            ))
        })?;
        let connection = match head.extensions().get::<ConnectionSlots>() {
            Some(slots) => Some(Arc::clone(&slots.0).try_acquire_owned().map_err(|_| {
                ConnectError::resource_exhausted(
                    "this connection has as many calls in flight as the server takes on one: \
                     try again later",
                )
            })?),
            None => None,
        };
        let without_token = match head.peer_addr() {
            Some(peer) if head.header(AUTHORIZATION).is_none() => Some(
                self.without_token
                    .take(peer.ip().to_canonical())
                    .ok_or_else(|| {
                        ConnectError::resource_exhausted(format!(
                            "this address has {} calls with no token in flight, the most the \
                             server takes from one: try again later, or with a token",
                            self.without_token.most
                        ))
                    })?,
            ),
            _ => None,
        };
        let bytes = match declared(head.headers()) {
            Some(declared) => {
                let bytes = declared.min(MAX_MESSAGE_BYTES as u64);
                let units = bytes.div_ceil(UNIT).max(1);
                if units > self.budget.units {
                    return Err(ConnectError::resource_exhausted(format!(
                        "a request of {bytes} bytes is more than this server reads at once"
                    )));
                }
                let units = u32::try_from(units).unwrap_or(u32::MAX);
                let permits = Arc::clone(&self.budget.bytes)
                    .try_acquire_many_owned(units)
                    .map_err(|_| ConnectError::resource_exhausted(BUSY))?;
                Some(permits)
            }
            // Metered as its bytes come.
            None => None,
        };
        head.extensions_mut().insert(Arc::new(Admitted {
            _call: call,
            _connection: connection,
            _bytes: bytes,
            _without_token: without_token,
        }));
        Ok(())
    }
}

/// The HTTP service `inner`, with the bytes of each request that declares no length taken
/// from a [`Budget`] as they come.
#[derive(Clone)]
pub(crate) struct Metered<S> {
    inner: S,
    budget: Budget,
}

impl<S> Metered<S> {
    pub(crate) fn new(inner: S, budget: Budget) -> Self {
        Self { inner, budget }
    }
}

impl<S, B> tower::Service<Request<B>> for Metered<S>
where
    S: tower::Service<
            Request<MeteredBody<B>>,
            Response = Response<axum::body::Body>,
            Error = Infallible,
        >,
    S::Future: Send + 'static,
    B: Body<Data = Bytes> + Unpin,
    B::Error: Into<Box<dyn StdError + Send + Sync>>,
{
    type Response = Response<axum::body::Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request<B>) -> Self::Future {
        if declared(request.headers()).is_some() {
            let answer = self
                .inner
                .call(request.map(|inner| MeteredBody { inner, meter: None }));
            return Box::pin(answer);
        }
        let taken = Arc::new(Taken(Mutex::new(None)));
        // The permits go with the call, as those of a declared length do.
        request.extensions_mut().insert(Arc::clone(&taken));
        let refused = Arc::new(AtomicBool::new(false));
        let meter = Meter {
            budget: self.budget.clone(),
            read: 0,
            units: 0,
            taken,
            refused: Arc::clone(&refused),
        };
        let headers = request.headers().clone();
        let answer = self.inner.call(request.map(|inner| MeteredBody {
            inner,
            meter: Some(meter),
        }));
        Box::pin(async move {
            let answer = answer.await;
            // The service answers a body that failed as a failure of its own: the answer is
            // the refusal of the limit, in the call's protocol.
            if refused.load(Ordering::SeqCst) {
                return Ok(ConnectError::resource_exhausted(BUSY)
                    .into_http_response(&headers)
                    .map(axum::body::Body::new));
            }
            answer
        })
    }
}

/// Why a call is refused when the bytes of requests being read are at the limit.
const BUSY: &str =
    "the server is reading as many bytes of requests as it takes at once: try again later";

/// The permits a request that declares no length took so far, held until its call ends.
struct Taken(Mutex<Option<OwnedSemaphorePermit>>);

/// What a request's body took of its budget.
struct Meter {
    budget: Budget,
    /// The bytes read so far.
    read: u64,
    /// The permits taken for them.
    units: u64,
    taken: Arc<Taken>,
    /// Set once the budget had not the permits of the bytes read.
    refused: Arc<AtomicBool>,
}

impl Meter {
    /// Takes the permits of `more` bytes read: false if the budget has not that many.
    fn take(&mut self, more: usize) -> bool {
        self.read = self.read.saturating_add(more as u64);
        let units = self.read.div_ceil(UNIT);
        let Some(needed) = units.checked_sub(self.units).filter(|needed| *needed > 0) else {
            return true;
        };
        let permits = u32::try_from(needed).ok().and_then(|needed| {
            Arc::clone(&self.budget.bytes)
                .try_acquire_many_owned(needed)
                .ok()
        });
        let Some(permits) = permits else {
            self.refused.store(true, Ordering::SeqCst);
            return false;
        };
        self.units = units;
        let mut taken = self.taken.0.lock().unwrap_or_else(PoisonError::into_inner);
        match taken.as_mut() {
            Some(held) => held.merge(permits),
            None => *taken = Some(permits),
        }
        true
    }
}

/// A request's body, whose bytes are taken from the budget as they come when it declares no
/// length.
pub(crate) struct MeteredBody<B> {
    inner: B,
    meter: Option<Meter>,
}

impl<B> Body for MeteredBody<B>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: Into<Box<dyn StdError + Send + Sync>>,
{
    type Data = Bytes;
    type Error = Box<dyn StdError + Send + Sync>;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let (Some(meter), Some(data)) = (&mut this.meter, frame.data_ref())
                    && !meter.take(data.len())
                {
                    return Poll::Ready(Some(Err(BUSY.into())));
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(error.into()))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use connectrpc::ErrorCode;

    use super::*;

    /// What `admission` answers a request that declares `length` bytes.
    async fn admit(admission: &Admission, length: u64) -> Result<(), ConnectError> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, length.into());
        let mut extensions = http::Extensions::new();
        let mut head = RequestHead::new(
            "/mono/urd.repo.v1.Repo/HasContents",
            &headers,
            &mut extensions,
        );
        admission.intercept_head(&mut head).await
    }

    #[tokio::test]
    async fn a_request_of_all_the_bytes_read_at_once_is_let_in_and_one_more_is_refused() {
        let admission = Admission::new(&Limits {
            request_bytes: 4 * UNIT,
            ..Limits::default()
        });
        admit(&admission, 4 * UNIT).await.unwrap();
        let error = admit(&admission, 4 * UNIT + 1).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ResourceExhausted);
        assert_eq!(
            error.message.as_deref(),
            Some("a request of 4097 bytes is more than this server reads at once")
        );
        // Its permits came back with it.
        admit(&admission, 4 * UNIT).await.unwrap();
    }

    /// A service that is ready, or not, as it is told.
    #[derive(Clone)]
    struct Told(bool);

    impl<B> tower::Service<Request<B>> for Told {
        type Response = Response<axum::body::Body>;
        type Error = Infallible;
        type Future = std::future::Ready<Result<Self::Response, Infallible>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
            if self.0 {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }

        fn call(&mut self, _: Request<B>) -> Self::Future {
            std::future::ready(Ok(Response::new(axum::body::Body::empty())))
        }
    }

    #[test]
    fn a_metered_service_is_ready_when_the_service_it_wraps_is() {
        let budget = Admission::new(&Limits::default()).budget();
        let mut cx = Context::from_waker(std::task::Waker::noop());
        for ready in [true, false] {
            let mut metered = Metered::new(Told(ready), budget.clone());
            let polled =
                tower::Service::<Request<axum::body::Body>>::poll_ready(&mut metered, &mut cx);
            assert_eq!(polled.is_ready(), ready);
        }
    }

    #[test]
    fn a_metered_body_ends_and_is_as_long_as_the_body_it_wraps() {
        let metered = |inner| MeteredBody { inner, meter: None };
        let full = || axum::body::Body::from("ok\n");
        let empty = axum::body::Body::empty;
        assert_eq!(metered(full()).size_hint().exact(), Some(3));
        assert!(!metered(full()).is_end_stream());
        assert_eq!(metered(empty()).size_hint().exact(), Some(0));
        assert!(metered(empty()).is_end_stream());
    }
}
