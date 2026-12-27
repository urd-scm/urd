//! The service: connections on the helper's socket, one thread each, one request at a
//! time, each checked by [`Helper`] and written to the log.
//!
//! A connection's caller is the peer's credentials when it connected (`SO_PEERCRED`). A
//! connection refused (root, or a limit on connections) gets the refusal as the answer to
//! its first request, then is closed. A request is read whole, with the descriptors sent
//! with its bytes, within [`ServerLimits::request_time`] of its first byte; a frame too
//! long, a body that is not a request, or other descriptors than its verb takes end the
//! connection after a [`Response::Malformed`].
//!
//! The log gets one line per request: the caller, the verb, the outcome. Registering and
//! unregistering backing files, which a daemon may do for every file it opens, are written
//! when refused or failed, and counted in the line that ends the connection.

use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::policy::{Caller, Helper, System};
use crate::protocol::Response;

/// The limits of the service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerLimits {
    /// Connections at once, in all.
    pub connections: usize,
    /// Connections at once, per user.
    pub connections_per_user: usize,
    /// The time to send a whole request once its first byte came, and to take a response.
    pub request_time: Duration,
}

impl Default for ServerLimits {
    fn default() -> ServerLimits {
        ServerLimits {
            connections: 128,
            connections_per_user: 8,
            request_time: Duration::from_secs(10),
        }
    }
}

/// Where the log's lines go.
pub type Log = Box<dyn Fn(&str) + Send + Sync>;

/// The log on standard error, which systemd sends to the journal.
pub fn stderr_log() -> Log {
    Box::new(|line| eprintln!("{line}"))
}

/// The connections open, in all and per user.
#[derive(Default)]
struct Counts {
    all: usize,
    per_user: std::collections::BTreeMap<u32, usize>,
}

/// The service over a helper.
pub struct Server<S: System<Fd = OwnedFd>> {
    helper: Helper<S>,
    limits: ServerLimits,
    log: Log,
    counts: Mutex<Counts>,
}

impl<S: System<Fd = OwnedFd> + 'static> Server<S> {
    /// The service of `helper`, with `limits`, writing to `log`.
    pub fn new(helper: Helper<S>, limits: ServerLimits, log: Log) -> Arc<Server<S>> {
        Arc::new(Server {
            helper,
            limits,
            log,
            counts: Mutex::new(Counts::default()),
        })
    }

    /// The helper.
    pub fn helper(&self) -> &Helper<S> {
        &self.helper
    }

    /// Takes connections on `listener` for ever, each on a thread of its own.
    ///
    /// # Errors
    ///
    /// If `listener` fails for another reason than a connection that went away or a lack
    /// of descriptors (after which it waits a little and goes on).
    pub fn serve(self: &Arc<Self>, listener: &UnixListener) -> io::Result<()> {
        let _ = listener;
        todo!()
    }

    /// Serves `stream`, whose caller its peer's credentials give, on a thread of its own.
    pub fn spawn(self: &Arc<Self>, stream: UnixStream) {
        let _ = stream;
        todo!()
    }

    /// Serves the connection `stream` of `caller` until it ends.
    pub fn handle(&self, stream: &UnixStream, caller: Caller) {
        let _ = (stream, caller, Response::Done);
        todo!()
    }
}

/// The credentials of the peer of `stream`, as it connected.
///
/// # Errors
///
/// The system's.
pub fn peer(stream: &UnixStream) -> io::Result<Caller> {
    let _ = stream;
    todo!()
}
