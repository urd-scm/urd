//! A server of one layer, on a runtime of its own, in the calling process: what the tests at
//! the protocol level start, stop and start again.

use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use urd_env::{Env, RealEnv};
use urd_types::id::TreeId;
use urd_vfs::MemSource;

use crate::norefs::NoRefs;
use crate::workspace::{self, SpikeVfs};
use crate::{handles, ours, theirs};

/// The layers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    /// The layer of our own.
    Ours,
    /// `nfsserve`, its file handles as it makes them.
    Nfsserve,
    /// `nfsserve`, with handles that stay valid across restarts.
    NfsserveStable,
}

impl Layer {
    pub const ALL: [Self; 3] = [Self::Ours, Self::Nfsserve, Self::NfsserveStable];

    pub fn name(self) -> &'static str {
        match self {
            Self::Ours => "ours",
            Self::Nfsserve => "nfsserve",
            Self::NfsserveStable => "nfsserve-stable",
        }
    }
}

/// A server running.
pub struct Running {
    rt: tokio::runtime::Runtime,
    pub port: u16,
    pub vfs: Arc<SpikeVfs>,
    ours: Option<Arc<ours::Server<NoRefs<SpikeVfs>>>>,
}

impl Running {
    /// Serves the workspace kept in `state` over `base`, from `source`, on a port of
    /// 127.0.0.1.
    pub fn start(layer: Layer, state: &Path, source: MemSource, base: TreeId) -> io::Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let (port, vfs, ours) = rt.block_on(async {
            let env = RealEnv::new();
            let vfs = Arc::new(workspace::open(&env, state, source, base).await?);
            let salt = workspace::salt(&env, state)?;
            let verifier = env.random_u64()?;
            match layer {
                Layer::Ours => {
                    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
                    let port = listener.local_addr()?.port();
                    let server = Arc::new(ours::Server::new(
                        Arc::new(NoRefs(Arc::clone(&vfs))),
                        salt,
                        verifier,
                    ));
                    tokio::spawn(Arc::clone(&server).serve(listener));
                    Ok::<_, io::Error>((port, vfs, Some(server)))
                }
                Layer::Nfsserve | Layer::NfsserveStable => {
                    use nfsserve::tcp::{NFSTcp, NFSTcpListener};
                    let stable = (layer == Layer::NfsserveStable).then_some(salt);
                    let fs = theirs::Theirs::new(Arc::new(NoRefs(Arc::clone(&vfs))), stable, false);
                    let listener = NFSTcpListener::bind("127.0.0.1:0", fs).await?;
                    let port = listener.get_listen_port();
                    tokio::spawn(async move {
                        let _ = listener.handle_forever().await;
                    });
                    Ok((port, vfs, None))
                }
            }
        })?;
        Ok(Self {
            rt,
            port,
            vfs,
            ours,
        })
    }

    pub fn addr(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    /// Runs `future` on the server's runtime.
    pub fn block_on<T>(&self, future: impl Future<Output = T>) -> T {
        self.rt.block_on(future)
    }

    /// Stops: closes the handles kept, makes every change durable, and ends every task.
    pub fn stop(self) -> io::Result<()> {
        let Self { rt, vfs, ours, .. } = self;
        rt.block_on(async {
            if let Some(server) = &ours {
                handles::close_all(&*vfs, &server.handles).await;
            }
            vfs.sync()
                .await
                .map_err(|error| io::Error::other(error.to_string()))?;
            vfs.overlay().close().await
        })?;
        drop(ours);
        drop(vfs);
        rt.shutdown_timeout(Duration::from_secs(1));
        Ok(())
    }
}
