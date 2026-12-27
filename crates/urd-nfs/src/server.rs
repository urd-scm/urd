//! The server: connections taken on the loopback, each call parsed, checked and answered by
//! a workspace's core.
//!
//! # Inline first
//!
//! Each connection has a reader and a writer. The reader takes a record and makes its call
//! a future, polled once on the spot with a waker that does nothing: a call the core
//! answers without a fetch or the disk completes there, and its reply goes to the writer at
//! once; any other is handed to a task, and its reply follows when it completes. The writer
//! joins the replies that wait into one write.
//!
//! # Who may call
//!
//! A connection from an address that is not the loopback is closed at once, and so is one
//! from a port anyone may bind when [`Options::reserved_ports`] asks for the ports only
//! root binds, as the kernel's client connects from. A call must carry `AUTH_SYS`
//! credentials of the daemon's user ([`Options::owner`]) or of root, whose calls are taken
//! as the daemon's user's; any other is refused (`AUTH_TOOWEAK`). The `NULL` procedures,
//! pings, need none.
//!
//! # Stopping
//!
//! [`Serving::stop`] closes the connections at once, without the replies of the calls under
//! way: a client sends them again to the next server, which serves the same handles.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll, Waker};

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;
use urd_env::{Env, FileOf, Listener as _, Net as _};
use urd_vfs::{Durability, Overlay, Owner, ROOT, Source, Vfs};

use crate::handles::{DEFAULT_KEPT, Handles, close_all};
use crate::proto::{HANDLE_LEN, mountstat, procs};
use crate::request::{Body, Call, MountRequest, Parsed, Request, parse};
use crate::rpc::{self, AcceptStat, Auth, AuthStat, AuthSys};
use crate::shown::{Hidden, Shown};

/// How a workspace is served.
#[derive(Clone, Debug)]
pub struct Options {
    /// The owner of every inode: the daemon's user and group. Calls of another user than it
    /// or root are refused.
    pub owner: Owner,
    /// The bytes of `.urd/mount`, at the top of the mount; `None` for a mount without
    /// `.urd`.
    pub urd: Option<Vec<u8>>,
    /// The folders left out, by directory.
    pub hidden: Hidden,
    /// Whether a connection must come from a port only root binds (below 1024), as the
    /// kernel's client connects: a process of another user can't connect then. Off by
    /// default.
    pub reserved_ports: bool,
    /// Whether connections from addresses other than the loopback are taken: for a
    /// simulation, whose hosts have addresses of their own. Off by default.
    pub any_address: bool,
    /// The most handles of the core kept open: [`DEFAULT_KEPT`] by default.
    pub kept: usize,
}

impl Options {
    /// The options of a mount whose inodes belong to `owner`: no `.urd`, nothing left out.
    pub fn new(owner: Owner) -> Self {
        Self {
            owner,
            urd: None,
            hidden: Hidden::new(),
            reserved_ports: false,
            any_address: false,
            kept: DEFAULT_KEPT,
        }
    }
}

/// What the server counts, for a check or a diagnosis.
#[derive(Debug, Default)]
pub struct Stats {
    /// The calls answered on their first poll, where they were read.
    pub inline: AtomicU64,
    /// The calls answered from a task.
    pub later: AtomicU64,
    /// The connections refused, by their address or port.
    pub refused: AtomicU64,
    /// The calls of each procedure of NFS, by number.
    pub procs: [AtomicU64; procs::COUNT],
}

/// The server of one workspace.
pub struct Server<E: Env, S: Source, O: Overlay<File = FileOf<E>>> {
    pub(crate) env: E,
    pub(crate) vfs: Arc<Vfs<E, S, O>>,
    salt: u64,
    pub(crate) verifier: u64,
    pub(crate) options: Options,
    pub(crate) handles: Handles,
    pub(crate) shown: Shown,
    stats: Stats,
}

/// A call that did not complete on its first poll, and its reply when it does: none for a
/// record that takes none.
type Later = Pin<Box<dyn Future<Output = Option<Vec<u8>>> + Send>>;

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Server<E, S, O> {
    /// The server of `vfs`, whose file handles carry `salt` (the same across the starts of
    /// a workspace, so that a client's handles stay good; another for each workspace), and
    /// whose WRITE answers carry `verifier` (new at each start, so that a client sends again
    /// what an earlier one answered as unstable). The core must count no lookups
    /// ([`Lookups::Uncounted`](urd_vfs::Lookups::Uncounted)): an NFS client never says it
    /// forgot one.
    pub fn new(env: E, vfs: Arc<Vfs<E, S, O>>, salt: u64, verifier: u64, options: Options) -> Self {
        let shown = Shown::new(options.urd.clone(), options.hidden.clone(), env.now());
        Self {
            handles: Handles::new(options.kept),
            env,
            vfs,
            salt,
            verifier,
            options,
            shown,
            stats: Stats::default(),
        }
    }

    /// The core it serves.
    pub fn vfs(&self) -> &Arc<Vfs<E, S, O>> {
        &self.vfs
    }

    /// What it counted.
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// The handles of the core it keeps open.
    pub fn kept_handles(&self) -> usize {
        self.handles.len()
    }

    /// The file handle of the inode `ino`: the workspace's salt, then the number, both
    /// big-endian.
    pub fn file_handle(&self, ino: u64) -> [u8; HANDLE_LEN] {
        let mut handle = [0; HANDLE_LEN];
        handle[..8].copy_from_slice(&self.salt.to_be_bytes());
        handle[8..].copy_from_slice(&ino.to_be_bytes());
        handle
    }

    /// The handle of the top of the workspace, as MOUNT gives it.
    pub fn root_handle(&self) -> [u8; HANDLE_LEN] {
        self.file_handle(ROOT)
    }

    /// The salt of its handles, as FSINFO's file system id too.
    pub(crate) fn salt(&self) -> u64 {
        self.salt
    }

    /// Listens on `port` of the loopback (`0` picks a free one) and serves each connection
    /// until [`Serving::stop`].
    ///
    /// # Errors
    ///
    /// If the port can't be bound.
    pub async fn serve(self: &Arc<Self>, port: u16) -> io::Result<Serving>
    where
        E: 'static,
        S: 'static,
        O: 'static,
    {
        let listener = self.env.net().bind(port).await?;
        let port = listener.local_port()?;
        let stop = Arc::new(Stop::default());
        let server = Arc::clone(self);
        let stopped = Arc::clone(&stop);
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                let accepted = tokio::select! {
                    accepted = listener.accept() => accepted,
                    Some(_) = connections.join_next(), if !connections.is_empty() => continue,
                    () = stopped.wait() => break,
                };
                let Ok((stream, peer)) = accepted else {
                    continue;
                };
                if !server.takes(peer) {
                    server.stats.refused.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let server = Arc::clone(&server);
                let stopped = Arc::clone(&stopped);
                connections.spawn(async move {
                    if let Err(error) = server.connection(stream, &stopped).await {
                        tracing::debug!(%error, %peer, "an NFS connection ended");
                    }
                });
            }
            // Every connection ends at once, and the server is no longer held.
            while connections.join_next().await.is_some() {}
        });
        Ok(Serving {
            port,
            stop,
            task: Some(task),
        })
    }

    /// Whether a connection from `peer` is taken.
    fn takes(&self, peer: SocketAddr) -> bool {
        (self.options.any_address || peer.ip().is_loopback())
            && (!self.options.reserved_ports || peer.port() < 1024)
    }

    async fn connection<T>(self: Arc<Self>, stream: T, stop: &Arc<Stop>) -> io::Result<()>
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
        E: 'static,
        S: 'static,
        O: 'static,
    {
        let (read, mut write) = tokio::io::split(stream);
        let (replies, mut queue) = mpsc::unbounded_channel::<Vec<u8>>();
        let writing = Arc::clone(stop);
        let writer = tokio::spawn(async move {
            let mut batch = Vec::new();
            loop {
                let reply = tokio::select! {
                    reply = queue.recv() => reply,
                    () = writing.wait() => None,
                };
                let Some(reply) = reply else {
                    break;
                };
                batch.clear();
                batch.extend_from_slice(&reply);
                while batch.len() < 1 << 20 {
                    match queue.try_recv() {
                        Ok(more) => batch.extend_from_slice(&more),
                        Err(_) => break,
                    }
                }
                if writing.is_stopped() || write.write_all(&batch).await.is_err() {
                    break;
                }
            }
        });
        let mut read = BufReader::with_capacity(256 << 10, read);
        let mut record = Vec::new();
        let mut calls = JoinSet::new();
        loop {
            while calls.try_join_next().is_some() {}
            let more = tokio::select! {
                more = rpc::read_record(&mut read, &mut record) => more?,
                () = stop.wait() => false,
            };
            if !more {
                break;
            }
            match self.dispatch(std::mem::take(&mut record)) {
                Ok(reply) => {
                    self.stats.inline.fetch_add(1, Ordering::Relaxed);
                    if let Some(reply) = reply {
                        let _ = replies.send(reply);
                    }
                }
                Err(later) => {
                    self.stats.later.fetch_add(1, Ordering::Relaxed);
                    let (replies, stop) = (replies.clone(), Arc::clone(stop));
                    calls.spawn(async move {
                        // A call under way when the server stops is dropped between two
                        // steps of the core, which leave it whole: the client sends it
                        // again.
                        tokio::select! {
                            reply = later => {
                                if let Some(reply) = reply {
                                    let _ = replies.send(reply);
                                }
                            }
                            () = stop.wait() => {}
                        }
                    });
                }
            }
        }
        while calls.join_next().await.is_some() {}
        drop(replies);
        let _ = writer.await;
        Ok(())
    }

    /// The reply to the call in `record` if it completed on its first poll (none for a
    /// record that takes none); else the call, to finish elsewhere.
    ///
    /// # Errors
    ///
    /// The call, which did not complete.
    pub fn dispatch(self: &Arc<Self>, record: Vec<u8>) -> Result<Option<Vec<u8>>, Later>
    where
        E: 'static,
        S: 'static,
        O: 'static,
    {
        let server = Arc::clone(self);
        let mut call: Later = Box::pin(async move { server.answer(&record).await });
        match call.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(reply) => Ok(reply),
            Poll::Pending => Err(call),
        }
    }

    /// The reply to the call in `record`; none for a record that takes none.
    async fn answer(&self, record: &[u8]) -> Option<Vec<u8>> {
        let call = match parse(record) {
            Parsed::Call(call) => call,
            Parsed::Refused(refusal) => return Some(refusal.reply()),
            Parsed::Ignored => return None,
        };
        let xid = call.header.xid;
        let ping = matches!(
            call.body,
            Body::Nfs(Request::Null) | Body::Mount(MountRequest::Null)
        );
        let caller = match call.header.auth {
            Auth::Sys(sys) if sys.uid == self.options.owner.uid => sys,
            // Root is taken as the daemon's user.
            Auth::Sys(sys) if sys.uid == 0 => {
                AuthSys::new(self.options.owner.uid, self.options.owner.gid, sys.groups())
            }
            _ if ping => AuthSys::new(self.options.owner.uid, self.options.owner.gid, &[]),
            _ => return Some(rpc::auth_error(xid, AuthStat::TooWeak)),
        };
        Some(match call.body {
            Body::Nfs(request) => {
                if let Some(count) = usize::try_from(call.header.proc_)
                    .ok()
                    .and_then(|proc_| self.stats.procs.get(proc_))
                {
                    count.fetch_add(1, Ordering::Relaxed);
                }
                let mut reply = rpc::accepted(xid, AcceptStat::Success, 256);
                self.nfs(&request, &caller, &mut reply).await;
                if request.changes_metadata() {
                    // What a client was told is done outlives a crash of the daemon.
                    if let Err(error) = self.vfs.persist(Durability::Process).await {
                        tracing::warn!(%error, "an answer of NFS was not made durable");
                    }
                }
                rpc::finish(reply)
            }
            Body::Mount(request) => self.mount(&call, request),
        })
    }

    /// MOUNT version 3: every path mounts the top of the workspace.
    fn mount(&self, call: &Call<'_>, request: MountRequest<'_>) -> Vec<u8> {
        let xid = call.header.xid;
        match request {
            MountRequest::Null | MountRequest::Umnt { .. } | MountRequest::Umntall => {
                rpc::bare(xid, AcceptStat::Success)
            }
            MountRequest::Mnt { .. } => {
                let mut reply = rpc::accepted(xid, AcceptStat::Success, 40);
                reply
                    .u32(mountstat::OK)
                    .opaque(&self.root_handle())
                    .u32(1)
                    .u32(rpc::AUTH_SYS);
                rpc::finish(reply)
            }
            // Nobody is listed.
            MountRequest::Dump => {
                let mut reply = rpc::accepted(xid, AcceptStat::Success, 4);
                reply.bool(false);
                rpc::finish(reply)
            }
            // `/`, to everyone.
            MountRequest::Export => {
                let mut reply = rpc::accepted(xid, AcceptStat::Success, 20);
                reply.bool(true).opaque(b"/").bool(false).bool(false);
                rpc::finish(reply)
            }
        }
    }

    /// Closes every handle of the core it keeps.
    pub async fn close_handles(&self) {
        close_all(&*self.vfs, self.handles.drain()).await;
    }
}

/// Whether the server stopped, and the wake-up of those that wait for it.
#[derive(Debug, Default)]
struct Stop {
    stopped: AtomicBool,
    notify: Notify,
}

impl Stop {
    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    async fn wait(&self) {
        loop {
            // Made before the flag is read: it takes a wake-up given in between.
            let woken = self.notify.notified();
            if self.is_stopped() {
                return;
            }
            woken.await;
        }
    }
}

/// A server listening, until stopped.
#[derive(Debug)]
pub struct Serving {
    port: u16,
    stop: Arc<Stop>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Serving {
    /// The port it listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Stops listening and closes every connection at once, without the replies of the
    /// calls under way; returns once the port is free and every connection ended.
    pub async fn stop(mut self) {
        self.stop.stop();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.stop.stop();
    }
}
