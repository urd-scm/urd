//! The connection of a session to the kernel, which outlives the requests: notifications
//! ([`notify`](crate::notify)) and backing files ([`passthrough`](crate::passthrough)) go
//! through it, from any thread.

use std::fmt;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;

use crate::init::Negotiated;

/// The connection of a session to the kernel: the session's descriptor of the device and
/// what INIT agreed. Cheap to clone, and usable from any thread, during and after the
/// handling of requests.
#[derive(Clone)]
pub struct Connection {
    inner: Arc<Inner>,
}

struct Inner {
    fd: Arc<OwnedFd>,
    negotiated: Negotiated,
}

impl Connection {
    pub(crate) fn new(fd: Arc<OwnedFd>, negotiated: Negotiated) -> Connection {
        Connection {
            inner: Arc::new(Inner { fd, negotiated }),
        }
    }

    /// What INIT agreed.
    pub fn negotiated(&self) -> &Negotiated {
        &self.inner.negotiated
    }

    /// The session's descriptor of the device.
    pub(crate) fn fd(&self) -> &Arc<OwnedFd> {
        &self.inner.fd
    }
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("fd", &self.inner.fd.as_raw_fd())
            .field("negotiated", &self.inner.negotiated)
            .finish()
    }
}
