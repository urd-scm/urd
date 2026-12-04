//! The simulated network of one host: `turmoil`'s TCP, traced.
//!
//! turmoil delivers each segment after a latency the seed picks, and its partitions drop the
//! segments in flight. Its TCP never resends, so a stream that lost a segment to a partition
//! stalls for good, without an error: every read needs a timeout, and a stalled stream must
//! be replaced. Its `connect` completes only once the other side accepts.
//!
//! A host that crashes closes its streams as its software would: the other ends see the end
//! of the stream at once, where after a real power cut they would wait for a timeout.
//!
//! # Closing sockets in a fixed order
//!
//! Closing a turmoil socket sends a segment, whose latency comes from the simulation's
//! random stream, so the order sockets close in shapes the rest of the run. When a host
//! crashes or restarts, turmoil drops its tokio runtime, and tokio drops the tasks in an
//! order that depends on task ids, which come from a counter shared by the whole process:
//! another test running at the same time changes them. So while a host is torn down, a
//! socket dropped with its task is parked in [`Sockets`], and they all close when the last
//! handle of that life goes, in the order they were opened.

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::HostHandle;
use super::trace::{EventKind, fingerprint};
use crate::{Listener, Net};

/// A host's simulated network.
#[derive(Clone, Debug)]
pub struct SimNet {
    pub(crate) host: HostHandle,
    pub(crate) sockets: Arc<Sockets>,
}

/// A simulated listening socket.
pub struct SimListener {
    /// `None` only while dropped.
    inner: Option<turmoil::net::TcpListener>,
    number: u64,
    host: HostHandle,
    sockets: Arc<Sockets>,
}

/// A simulated stream.
pub struct SimStream {
    /// `None` only while dropped.
    inner: Option<turmoil::net::TcpStream>,
    number: u64,
    host: HostHandle,
    sockets: Arc<Sockets>,
    /// The other end, as `host:port`.
    peer: String,
}

/// A socket parked until it can close in order.
#[allow(dead_code, reason = "held only to be dropped, which closes it")]
enum Socket {
    Listener(turmoil::net::TcpListener),
    Stream(turmoil::net::TcpStream),
}

/// The sockets of one life of a host: it numbers them as they open, and closes the ones
/// parked during a crash or restart in that order (see the module's documentation).
#[derive(Default)]
pub(crate) struct Sockets {
    opened: AtomicU64,
    parked: Mutex<Vec<(u64, Socket)>>,
}

impl Sockets {
    fn number(&self) -> u64 {
        self.opened.fetch_add(1, Ordering::Relaxed)
    }

    /// Closes `socket` now, or, while its host is torn down, when the last handle goes.
    fn close(&self, host: &HostHandle, number: u64, socket: Socket) {
        if host.tearing_down() {
            self.parked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((number, socket));
        }
    }
}

impl Drop for Sockets {
    fn drop(&mut self) {
        let parked = self
            .parked
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        parked.sort_by_key(|&(number, _)| number);
        for (_, socket) in parked.drain(..) {
            drop(socket);
        }
    }
}

impl fmt::Debug for Sockets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sockets")
            .field("opened", &self.opened.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for SimListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimListener")
            .field("local_port", &self.local_port().ok())
            .field("number", &self.number)
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for SimStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimStream")
            .field("peer", &self.peer)
            .field("number", &self.number)
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

impl Drop for SimListener {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            self.sockets
                .close(&self.host, self.number, Socket::Listener(inner));
        }
    }
}

impl Drop for SimStream {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            self.sockets
                .close(&self.host, self.number, Socket::Stream(inner));
        }
    }
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "the socket is closed")
}

/// Refuses a handle used outside its simulation, or from a past life of its host.
fn usable(host: &HostHandle) -> io::Result<()> {
    if !turmoil::in_simulation() {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "the simulated network only works inside its simulation",
        ));
    }
    if !host.is_current() {
        return Err(super::stale());
    }
    Ok(())
}

/// The name of the host at `address`, and its port.
fn name_of(address: SocketAddr) -> String {
    match turmoil::reverse_lookup(address.ip()) {
        Some(name) => format!("{name}:{}", address.port()),
        None => address.to_string(),
    }
}

fn outcome<T>(result: &io::Result<T>) -> String {
    match result {
        Ok(_) => "ok".to_owned(),
        Err(e) => format!("{:?}", e.kind()),
    }
}

impl Net for SimNet {
    type Listener = SimListener;
    type Stream = SimStream;

    async fn bind(&self, port: u16) -> io::Result<SimListener> {
        usable(&self.host)?;
        let result = turmoil::net::TcpListener::bind(("0.0.0.0", port)).await;
        let bound = match &result {
            Ok(listener) => listener.local_addr().map_or(port, |a| a.port()),
            Err(_) => port,
        };
        self.host.record(
            EventKind::Net,
            format!("bind {bound} -> {}", outcome(&result)),
        );
        Ok(SimListener {
            inner: Some(result?),
            number: self.sockets.number(),
            host: self.host.clone(),
            sockets: self.sockets.clone(),
        })
    }

    async fn connect(&self, host: &str, port: u16) -> io::Result<SimStream> {
        usable(&self.host)?;
        let result = turmoil::net::TcpStream::connect((host, port)).await;
        let local = match &result {
            Ok(stream) => stream.local_addr().map_or(0, |a| a.port()),
            Err(_) => 0,
        };
        self.host.record(
            EventKind::Net,
            format!("connect {host}:{port} from {local} -> {}", outcome(&result)),
        );
        Ok(SimStream {
            inner: Some(result?),
            number: self.sockets.number(),
            host: self.host.clone(),
            sockets: self.sockets.clone(),
            peer: format!("{host}:{port}"),
        })
    }
}

impl Listener for SimListener {
    type Stream = SimStream;

    async fn accept(&self) -> io::Result<(SimStream, SocketAddr)> {
        usable(&self.host)?;
        let listener = self.inner.as_ref().ok_or_else(closed)?;
        let (inner, address) = listener.accept().await?;
        usable(&self.host)?;
        let peer = name_of(address);
        let port = listener.local_addr()?.port();
        self.host
            .record(EventKind::Net, format!("accept {port} from {peer}"));
        let stream = SimStream {
            inner: Some(inner),
            number: self.sockets.number(),
            host: self.host.clone(),
            sockets: self.sockets.clone(),
            peer,
        };
        Ok((stream, address))
    }

    fn local_port(&self) -> io::Result<u16> {
        let listener = self.inner.as_ref().ok_or_else(closed)?;
        Ok(listener.local_addr()?.port())
    }
}

impl SimStream {
    fn inner(&mut self) -> io::Result<Pin<&mut turmoil::net::TcpStream>> {
        usable(&self.host)?;
        self.inner.as_mut().map(Pin::new).ok_or_else(closed)
    }
}

impl AsyncRead for SimStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let poll = this.inner()?.poll_read(cx, buf);
        if let Poll::Ready(result) = &poll {
            let received = &buf.filled()[before..];
            let detail = match result {
                Ok(()) if received.is_empty() => format!("recv {} end", this.peer),
                Ok(()) => format!(
                    "recv {} +{} {}",
                    this.peer,
                    received.len(),
                    fingerprint(received)
                ),
                Err(e) => format!("recv {} {:?}", this.peer, e.kind()),
            };
            this.host.record(EventKind::Net, detail);
        }
        poll
    }
}

impl AsyncWrite for SimStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let poll = this.inner()?.poll_write(cx, buf);
        if let Poll::Ready(result) = &poll {
            let detail = match result {
                Ok(n) => format!(
                    "send {} +{n} {}",
                    this.peer,
                    fingerprint(&buf[..(*n).min(buf.len())])
                ),
                Err(e) => format!("send {} {:?}", this.peer, e.kind()),
            };
            this.host.record(EventKind::Net, detail);
        }
        poll
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().inner()?.poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let poll = this.inner()?.poll_shutdown(cx);
        if let Poll::Ready(result) = &poll {
            this.host.record(
                EventKind::Net,
                format!("shutdown {} -> {}", this.peer, outcome(result)),
            );
        }
        poll
    }
}
