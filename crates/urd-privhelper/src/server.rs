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

use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustix::io::Errno as Raw;
use rustix::net::sockopt::{Timeout, set_socket_timeout, socket_peercred};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};

use crate::policy::{Answer, Caller, Connection, Errno, Helper, System};
use crate::protocol::{MAX_FDS, Refusal, Request, Response, Verb, body_len, frame};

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
        loop {
            match listener.accept() {
                Ok((stream, _)) => self.spawn(stream),
                Err(e) => match e.raw_os_error().map(Raw::from_raw_os_error) {
                    Some(Raw::INTR | Raw::CONNABORTED | Raw::PROTO) => {}
                    Some(Raw::MFILE | Raw::NFILE | Raw::NOBUFS | Raw::NOMEM) => {
                        (self.log)(&format!("accept: {e}; waiting"));
                        #[allow(
                            clippy::disallowed_methods,
                            reason = "the service waits for descriptors to free up"
                        )]
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    _ => return Err(e),
                },
            }
        }
    }

    /// Serves `stream`, whose caller its peer's credentials give, on a thread of its own.
    pub fn spawn(self: &Arc<Self>, stream: UnixStream) {
        let caller = match peer(&stream) {
            Ok(caller) => caller,
            Err(e) => {
                (self.log)(&format!("a connection without credentials: {e}"));
                return;
            }
        };
        let slot = match self.take_slot(caller.uid) {
            Ok(slot) => slot,
            Err(detail) => {
                (self.log)(&format!(
                    "uid={} pid={} connection refused=limit {detail:?}",
                    caller.uid, caller.pid
                ));
                refuse_connection(&stream, &self.limits, Refusal::Limit, &detail);
                return;
            }
        };
        let server = Arc::clone(self);
        #[allow(
            clippy::disallowed_methods,
            reason = "one thread per connection, bounded by the limits on connections"
        )]
        let spawned = std::thread::Builder::new()
            .name(format!("uid {}", caller.uid))
            .spawn(move || {
                let _slot = slot;
                server.handle(&stream, caller);
            });
        if let Err(e) = spawned {
            (self.log)(&format!(
                "uid={} pid={} connection dropped: no thread ({e})",
                caller.uid, caller.pid
            ));
        }
    }

    /// Counts a connection of `uid`, if the limits allow; the slot gives it back when
    /// dropped.
    fn take_slot(self: &Arc<Self>, uid: u32) -> Result<Slot<S>, String> {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        let mine = counts.per_user.get(&uid).copied().unwrap_or(0);
        if counts.all >= self.limits.connections {
            return Err(format!(
                "the helper serves {} connections, the most it may",
                counts.all
            ));
        }
        if mine >= self.limits.connections_per_user {
            return Err(format!(
                "uid {uid} has {mine} connections to the helper, the most it may"
            ));
        }
        counts.all += 1;
        *counts.per_user.entry(uid).or_default() += 1;
        Ok(Slot {
            server: Arc::clone(self),
            uid,
        })
    }

    /// Serves the connection `stream` of `caller` until it ends.
    pub fn handle(&self, stream: &UnixStream, caller: Caller) {
        let who = format!("uid={} pid={}", caller.uid, caller.pid);
        let mut conn = match self.helper.connect(caller) {
            Ok(conn) => conn,
            Err(answer) => {
                let detail = answer_text(&answer);
                (self.log)(&format!("{who} connection {detail}"));
                if let Some(reason) = answer.refusal() {
                    refuse_connection(stream, &self.limits, reason, &detail);
                }
                return;
            }
        };
        if set_socket_timeout(stream, Timeout::Send, Some(self.limits.request_time)).is_err() {
            return;
        }
        let mut counts = (0usize, 0usize);
        loop {
            let (request, fds) = match read_request(stream, self.limits.request_time) {
                Ok(Some(read)) => read,
                Ok(None) => break,
                Err(Ending::Malformed(detail)) => {
                    (self.log)(&format!("{who} malformed {detail:?}"));
                    if send(stream, &Response::Malformed { detail }, None).is_ok() {
                        linger(stream);
                    }
                    break;
                }
                Err(Ending::Gone(detail)) => {
                    (self.log)(&format!("{who} connection lost: {detail}"));
                    break;
                }
            };
            let verb = request.verb().name();
            let what = describe(&request);
            let mut fds = fds.into_iter();
            let fd = fds.next();
            let (response, device, logged) = match self.answer(&mut conn, request, fd) {
                Ok((response, device)) => {
                    let line = match &response {
                        Response::BackingOpened { .. } => {
                            counts.0 += 1;
                            None
                        }
                        Response::Done if verb == Verb::BackingClose.name() => {
                            counts.1 += 1;
                            None
                        }
                        Response::Mounted { handle } => Some(format!("ok handle={handle}")),
                        _ => Some("ok".to_owned()),
                    };
                    (response, device, line)
                }
                Err(answer) => {
                    let line = Some(answer_text(&answer));
                    (to_response(answer), None, line)
                }
            };
            if let Some(line) = logged {
                (self.log)(&format!("{who} verb={verb}{what} {line}"));
            }
            for note in self.helper.take_notes() {
                (self.log)(&format!("{who} note: {note}"));
            }
            let sent = send(stream, &response, device.as_ref().map(AsFd::as_fd));
            if let Err(e) = sent {
                (self.log)(&format!("{who} connection lost: {e}"));
                break;
            }
        }
        let backing = conn.backing();
        self.helper.disconnect(conn);
        (self.log)(&format!(
            "{who} connection ended backing-open={} backing-close={} backing-left={backing}",
            counts.0, counts.1
        ));
    }

    /// Answers `request`, which came with the descriptor `fd` (as many as its verb takes);
    /// gives the response, and the descriptor to send with it.
    fn answer(
        &self,
        conn: &mut Connection<OwnedFd>,
        request: Request,
        fd: Option<OwnedFd>,
    ) -> Result<(Response, Option<OwnedFd>), Answer> {
        let fd = || fd.ok_or_else(|| Answer::Failed(Errno::BADF, "no descriptor".to_owned()));
        match request {
            Request::MountFuse {
                mountpoint,
                allow_root,
            } => {
                let (handle, device) = self.helper.mount_fuse(conn, &mountpoint, allow_root)?;
                let copy = rustix::io::fcntl_dupfd_cloexec(device, 0).map_err(|e| {
                    Answer::Failed(Errno(e.raw_os_error()), "copying the device".to_owned())
                })?;
                Ok((Response::Mounted { handle }, Some(copy)))
            }
            Request::BackingOpen { handle } => {
                let id = self.helper.backing_open(conn, handle, &fd()?)?;
                Ok((Response::BackingOpened { id }, None))
            }
            Request::BackingClose { handle, id } => {
                self.helper.backing_close(conn, handle, id)?;
                Ok((Response::Done, None))
            }
            Request::Bind { source } => {
                self.helper.bind(conn, &source, &fd()?)?;
                Ok((Response::Done, None))
            }
            Request::MountNfs { port, mountpoint } => {
                self.helper.mount_nfs(conn, port, &mountpoint)?;
                Ok((Response::Done, None))
            }
            Request::Unmount => {
                self.helper.unmount(conn, &fd()?)?;
                Ok((Response::Done, None))
            }
        }
    }
}

/// A connection counted against the limits, given back when dropped.
struct Slot<S: System<Fd = OwnedFd>> {
    server: Arc<Server<S>>,
    uid: u32,
}

impl<S: System<Fd = OwnedFd>> Drop for Slot<S> {
    fn drop(&mut self) {
        let mut counts = self
            .server
            .counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        counts.all = counts.all.saturating_sub(1);
        if let Some(n) = counts.per_user.get_mut(&self.uid) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                counts.per_user.remove(&self.uid);
            }
        }
    }
}

/// Answers a connection that is refused before its first request: the refusal is sent at
/// once (the client reads it as the answer to its request), and the connection closed.
fn refuse_connection(stream: &UnixStream, limits: &ServerLimits, reason: Refusal, detail: &str) {
    if set_socket_timeout(stream, Timeout::Send, Some(limits.request_time)).is_ok() {
        let refused = Response::Refused {
            reason,
            detail: detail.to_owned(),
        };
        let _ = send(stream, &refused, None);
    }
}

/// Ends the sending side, then reads and drops what the client still sends, a little of
/// it for a little while: a socket closed with bytes unread resets the connection, and the
/// client would lose the end of the answer.
fn linger(stream: &UnixStream) {
    const MAX: usize = 4 * crate::protocol::MAX_FRAME;
    let _ = rustix::net::shutdown(stream, rustix::net::Shutdown::Write);
    if set_socket_timeout(stream, Timeout::Recv, Some(Duration::from_millis(100))).is_err() {
        return;
    }
    let mut buf = [0u8; 4096];
    let mut dropped = 0;
    while dropped < MAX {
        match rustix::net::recv(stream, &mut buf, RecvFlags::empty()) {
            Ok((0, _)) => break,
            Ok((n, _)) => dropped += n,
            Err(Raw::INTR) => {}
            Err(_) => break,
        }
    }
}

/// What the log says of a request's arguments, after its verb.
fn describe(request: &Request) -> String {
    match request {
        Request::MountFuse {
            mountpoint,
            allow_root: false,
        } => format!(" path={mountpoint}"),
        Request::MountFuse {
            mountpoint,
            allow_root: true,
        } => format!(" path={mountpoint} allow-root"),
        Request::MountNfs { port, mountpoint } => format!(" port={port} path={mountpoint}"),
        Request::Bind { source } => format!(" source={source}"),
        Request::BackingOpen { handle } => format!(" handle={handle}"),
        Request::BackingClose { handle, id } => format!(" handle={handle} id={id}"),
        Request::Unmount => String::new(),
    }
}

/// How the line of a refused, unsupported or failed request ends.
fn answer_text(answer: &Answer) -> String {
    match answer {
        Answer::Refused(reason, detail) => format!("refused={} {detail:?}", reason.name()),
        Answer::Unsupported(detail) => format!("unsupported {detail:?}"),
        Answer::Failed(errno, detail) => format!("failed={} {detail:?}", errno.0),
    }
}

fn to_response(answer: Answer) -> Response {
    match answer {
        Answer::Refused(reason, detail) => Response::Refused { reason, detail },
        Answer::Unsupported(detail) => Response::Unsupported { detail },
        Answer::Failed(errno, detail) => Response::Failed {
            errno: errno.0,
            detail,
        },
    }
}

/// Why a connection ends before a request.
enum Ending {
    /// What the client sent is not a request: answered, then closed.
    Malformed(String),
    /// The client went away, or took too long.
    Gone(String),
}

/// Reads one request and its descriptors: `Ok(None)` if the client closed the connection
/// between requests.
fn read_request(
    stream: &UnixStream,
    time: Duration,
) -> Result<Option<(Request, Vec<OwnedFd>)>, Ending> {
    let mut fds = Vec::new();
    let mut header = [0u8; 4];
    // No time limit before a request: a daemon keeps its connection for its life.
    let _ = set_socket_timeout(stream, Timeout::Recv, None);
    let first = receive(stream, &mut header, &mut fds)?;
    if first == 0 {
        return Ok(None);
    }
    #[allow(
        clippy::disallowed_methods,
        reason = "the deadline of a request begun, against clients that send it slowly"
    )]
    let deadline = Instant::now() + time;
    fill(stream, &mut header, first, &mut fds, deadline)?;
    let len = body_len(header).map_err(|e| Ending::Malformed(format!("{e}")))?;
    let mut body = vec![0u8; len];
    fill(stream, &mut body, 0, &mut fds, deadline)?;
    let _ = set_socket_timeout(stream, Timeout::Recv, None);
    let request = Request::decode(&body).map_err(|e| Ending::Malformed(format!("{e}")))?;
    if fds.len() != request.fds() {
        return Err(Ending::Malformed(format!(
            "{} takes {} descriptors, not {}",
            request.verb().name(),
            request.fds(),
            fds.len()
        )));
    }
    Ok(Some((request, fds)))
}

/// Fills `buf` from `done` on, before `deadline`.
fn fill(
    stream: &UnixStream,
    buf: &mut [u8],
    mut done: usize,
    fds: &mut Vec<OwnedFd>,
    deadline: Instant,
) -> Result<(), Ending> {
    while done < buf.len() {
        #[allow(
            clippy::disallowed_methods,
            reason = "the deadline of a request begun, against clients that send it slowly"
        )]
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Ending::Gone(
                "the request didn't come whole in time".to_owned(),
            ));
        }
        set_socket_timeout(stream, Timeout::Recv, Some(left))
            .map_err(|e| Ending::Gone(format!("{e}")))?;
        let rest = buf.get_mut(done..).unwrap_or_default();
        let n = receive(stream, rest, fds)?;
        if n == 0 {
            return Err(Ending::Gone("the client went away in a request".to_owned()));
        }
        done += n;
    }
    Ok(())
}

/// Receives bytes into `buf`, and the descriptors sent with them into `fds`.
fn receive(stream: &UnixStream, buf: &mut [u8], fds: &mut Vec<OwnedFd>) -> Result<usize, Ending> {
    // Room for more descriptors than a request takes, so that a request with too many is
    // told apart from one whose descriptors didn't fit.
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS + 3))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let received = loop {
        match recvmsg(
            stream,
            &mut [IoSliceMut::new(buf)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC,
        ) {
            Ok(r) => break r,
            Err(Raw::INTR) => {}
            Err(Raw::AGAIN) => {
                return Err(Ending::Gone(
                    "the request didn't come whole in time".to_owned(),
                ));
            }
            Err(e) => return Err(Ending::Gone(format!("{e}"))),
        }
    };
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(received) = message {
            fds.extend(received);
        }
    }
    if received.flags.contains(ReturnFlags::CTRUNC) {
        return Err(Ending::Malformed("too many descriptors".to_owned()));
    }
    if fds.len() > MAX_FDS {
        return Err(Ending::Malformed(format!(
            "{} descriptors, more than a request takes",
            fds.len()
        )));
    }
    Ok(received.bytes)
}

/// Sends `response`, with `fd` if given, in one message.
fn send(stream: &UnixStream, response: &Response, fd: Option<BorrowedFd<'_>>) -> io::Result<()> {
    let bytes = frame(&response.encode());
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let fds: Vec<BorrowedFd<'_>> = fd.into_iter().collect();
    if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(io::Error::other("no room for the descriptor"));
    }
    let mut sent = 0;
    while sent < bytes.len() {
        let rest = bytes.get(sent..).unwrap_or_default();
        match sendmsg(
            stream,
            &[IoSlice::new(rest)],
            &mut control,
            SendFlags::NOSIGNAL,
        ) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => {
                sent += n;
                // The descriptor goes with the first bytes only.
                control = SendAncillaryBuffer::new(&mut []);
            }
            Err(Raw::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// The credentials of the peer of `stream`, as it connected.
///
/// # Errors
///
/// The system's.
pub fn peer(stream: &UnixStream) -> io::Result<Caller> {
    let cred = socket_peercred(stream)?;
    Ok(Caller {
        uid: cred.uid.as_raw(),
        gid: cred.gid.as_raw(),
        pid: cred.pid.as_raw_nonzero().get(),
    })
}
