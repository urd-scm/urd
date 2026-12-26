//! The layer of our own: ONC RPC over TCP, MOUNT v3 and NFS v3, answered by a
//! [`RequestFs`].
//!
//! Each connection has a reader and a writer. The reader takes a record, and makes its call a
//! future, polled once on the spot with a waker that does nothing: a call the core answers
//! without a fetch completes there, and its reply goes to the writer at once; any other is
//! handed to a task, and its reply follows when it completes. The writer joins the replies
//! that wait into one write.

mod nfs;
pub mod rpc;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, Waker};

use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use urd_vfs::{ROOT, RequestFs};

use crate::handles::Handles;
use crate::xdr::Dec;

pub use nfs::Snapshots;

pub const NFS_PROGRAM: u32 = 100_003;
pub const MOUNT_PROGRAM: u32 = 100_005;

/// What the layer counts.
#[derive(Debug, Default)]
pub struct Stats {
    /// Calls answered on their first poll.
    pub inline: AtomicU64,
    /// Calls answered from a task.
    pub later: AtomicU64,
    /// Calls by procedure of NFS.
    pub procs: [AtomicU64; 22],
}

/// The server of one workspace.
pub struct Server<F> {
    pub fs: Arc<F>,
    pub handles: Handles,
    pub dirs: Snapshots,
    /// Makes the file handles of this workspace: kept across restarts.
    pub salt: u64,
    /// Changes at each start: a client whose writes were answered "unstable" by another run
    /// sends them again.
    pub verifier: u64,
    pub uid: u32,
    pub gid: u32,
    pub stats: Stats,
    /// The whole overlay made durable before a change of names or attributes is answered,
    /// as NFSv3 asks of a server.
    pub stable_meta: bool,
}

type Later = Pin<Box<dyn Future<Output = Vec<u8>> + Send>>;

impl<F: RequestFs + 'static> Server<F> {
    pub fn new(fs: Arc<F>, salt: u64, verifier: u64) -> Self {
        Self {
            fs,
            handles: Handles::default(),
            dirs: Snapshots::default(),
            salt,
            verifier,
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
            stats: Stats::default(),
            stable_meta: false,
        }
    }

    /// The handle of `ino`: the workspace's salt, then the number.
    pub fn fh(&self, ino: u64) -> [u8; 16] {
        let mut fh = [0; 16];
        fh[..8].copy_from_slice(&self.salt.to_be_bytes());
        fh[8..].copy_from_slice(&ino.to_be_bytes());
        fh
    }

    /// Serves connections from `listener` until it fails.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) -> std::io::Result<()> {
        loop {
            let (stream, _) = listener.accept().await?;
            let server = Arc::clone(&self);
            tokio::spawn(async move {
                let _ = server.connection(stream).await;
            });
        }
    }

    async fn connection(self: Arc<Self>, stream: TcpStream) -> std::io::Result<()> {
        stream.set_nodelay(true)?;
        let (read, mut write) = stream.into_split();
        let (sender, mut replies) = mpsc::unbounded_channel::<Vec<u8>>();
        let writer = tokio::spawn(async move {
            let mut batch = Vec::new();
            while let Some(reply) = replies.recv().await {
                batch.clear();
                batch.extend_from_slice(&reply);
                while batch.len() < 1 << 20 {
                    match replies.try_recv() {
                        Ok(more) => batch.extend_from_slice(&more),
                        Err(_) => break,
                    }
                }
                if write.write_all(&batch).await.is_err() {
                    break;
                }
            }
        });
        let mut read = BufReader::with_capacity(256 << 10, read);
        while let Some(record) = rpc::read_record(&mut read).await? {
            match self.dispatch(record) {
                Ok(reply) => {
                    self.stats.inline.fetch_add(1, Ordering::Relaxed);
                    let _ = sender.send(reply);
                }
                Err(later) => {
                    self.stats.later.fetch_add(1, Ordering::Relaxed);
                    let sender = sender.clone();
                    tokio::spawn(async move {
                        let _ = sender.send(later.await);
                    });
                }
            }
        }
        drop(sender);
        let _ = writer.await;
        Ok(())
    }

    /// The reply to the call in `record`, if it completed on its first poll; else the call,
    /// to finish elsewhere.
    pub fn dispatch(self: &Arc<Self>, record: Vec<u8>) -> Result<Vec<u8>, Later> {
        let call = match rpc::parse_call(&record) {
            Ok(call) => call,
            Err(Some(xid)) => return Ok(rpc::rpc_mismatch(xid)),
            Err(None) => return Ok(Vec::new()),
        };
        let mut later: Later = match (call.prog, call.vers) {
            (NFS_PROGRAM, 3) => {
                if let Some(count) = self.stats.procs.get(call.proc_ as usize) {
                    count.fetch_add(1, Ordering::Relaxed);
                }
                // SETATTR, CREATE, MKDIR, SYMLINK, REMOVE, RMDIR, RENAME.
                if self.stable_meta && matches!(call.proc_, 2 | 8 | 9 | 10 | 12 | 13 | 14) {
                    let this = Arc::clone(self);
                    Box::pin(async move {
                        let fs = Arc::clone(&this.fs);
                        let reply = this.nfs(call, record).await;
                        // A failed sync leaves the reply as it is: the next one tries again.
                        let _ = crate::handles::stable(&*fs).await;
                        reply
                    })
                } else {
                    Box::pin(Arc::clone(self).nfs(call, record))
                }
            }
            (MOUNT_PROGRAM, 3) => return Ok(self.mount(call, &record)),
            (NFS_PROGRAM, _) => return Ok(rpc::prog_mismatch(call.xid, 3)),
            (MOUNT_PROGRAM, _) => return Ok(rpc::prog_mismatch(call.xid, 3)),
            _ => return Ok(rpc::bare(call.xid, rpc::PROG_UNAVAIL)),
        };
        match later.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(reply) => Ok(reply),
            Poll::Pending => Err(later),
        }
    }

    /// MOUNT v3: every path mounts the top of the workspace.
    fn mount(&self, call: rpc::Call, record: &[u8]) -> Vec<u8> {
        let mut args = Dec::new(&record[call.args..]);
        match call.proc_ {
            // NULL, UMNT, UMNTALL.
            0 | 3 | 4 => rpc::bare(call.xid, rpc::SUCCESS),
            // MNT.
            1 => {
                if args.opaque(1024).is_err() {
                    return rpc::bare(call.xid, rpc::GARBAGE_ARGS);
                }
                let mut enc = rpc::accepted(call.xid, rpc::SUCCESS, 64);
                enc.u32(0).opaque(&self.fh(ROOT)).u32(1).u32(rpc::AUTH_UNIX);
                rpc::finish(enc)
            }
            // DUMP: nobody is listed.
            2 => {
                let mut enc = rpc::accepted(call.xid, rpc::SUCCESS, 4);
                enc.bool(false);
                rpc::finish(enc)
            }
            // EXPORT: `/`, to everyone.
            5 => {
                let mut enc = rpc::accepted(call.xid, rpc::SUCCESS, 32);
                enc.bool(true).opaque(b"/").bool(false).bool(false);
                rpc::finish(enc)
            }
            _ => rpc::bare(call.xid, rpc::PROC_UNAVAIL),
        }
    }
}
