//! The limits of calls: how many are in flight, in all and on each connection, and how many
//! bytes of requests are being read.
//!
//! Each is a semaphore, and a call takes its permits before its body is read
//! ([`Admission`], the first interceptor of each service), trying once: a call past a limit
//! is refused at once with `resource_exhausted`, in its protocol, never queued. The permits
//! go with the call, in the extensions of its request, and come back when it ends, cut or
//! not. So memory stays bounded however many large calls come: a request counts for the
//! length it declares, or for the most a server reads of one ([`MAX_MESSAGE_BYTES`]) when
//! it declares none, and none is read past that.
//!
//! The time limit of a call is the service's own (see
//! [`ServiceOptions`](urd_rpc::ServiceOptions)).

use std::sync::Arc;

use connectrpc::{ConnectError, Interceptor, RequestHead};
use http::header::CONTENT_LENGTH;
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
    _bytes: OwnedSemaphorePermit,
}

/// The unit of the semaphore of bytes: a KiB, so that a count of permits fits a `u32`.
const UNIT: u64 = 1024;

/// The interceptor that takes the permits of each call, or refuses it.
pub(crate) struct Admission {
    calls: Arc<Semaphore>,
    calls_max: u32,
    bytes: Arc<Semaphore>,
    /// The permits of `bytes`, in [`UNIT`]s.
    units: u64,
}

impl Admission {
    /// The admission of calls within `limits`.
    pub(crate) fn new(limits: &Limits) -> Self {
        let units = limits.request_bytes.div_ceil(UNIT).max(1);
        Self {
            calls: Arc::new(Semaphore::new(limits.calls as usize)),
            calls_max: limits.calls,
            bytes: Arc::new(Semaphore::new(
                usize::try_from(units).unwrap_or(Semaphore::MAX_PERMITS),
            )),
            units,
        }
    }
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
        let most = MAX_MESSAGE_BYTES as u64;
        let declared = head
            .header(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        let bytes = declared.map_or(most, |declared| declared.min(most));
        let units = bytes.div_ceil(UNIT).max(1);
        if units > self.units {
            return Err(ConnectError::resource_exhausted(format!(
                "a request of {bytes} bytes is more than this server reads at once"
            )));
        }
        let units = u32::try_from(units).unwrap_or(u32::MAX);
        let bytes = Arc::clone(&self.bytes)
            .try_acquire_many_owned(units)
            .map_err(|_| {
                ConnectError::resource_exhausted(
                    "the server is reading as many bytes of requests as it takes at once: try \
                     again later",
                )
            })?;
        head.extensions_mut().insert(Arc::new(Admitted {
            _call: call,
            _connection: connection,
            _bytes: bytes,
        }));
        Ok(())
    }
}
