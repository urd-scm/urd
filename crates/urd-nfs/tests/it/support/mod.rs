//! What the tests share: a workspace on the real disk served on the loopback, and a client
//! that calls it.

#![allow(
    dead_code,
    unreachable_pub,
    reason = "each test crate uses a part of the support"
)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

pub mod client;
#[path = "../../../../urd-vfs/tests/support/mod.rs"]
mod vfs;

use std::path::PathBuf;
use std::sync::Arc;

use urd_env::{Env, Net as _, RealEnv, StreamOf};
use urd_meta::LocalMeta;
use urd_nfs::{Server, Serving};
use urd_types::id::TreeId;
use urd_vfs::{FileCache, Lookups, MemSource, Options, Owner, StoreOverlay, Vfs};
pub use vfs::{BaseItem, build_base, remove_tree, runtime, scratch_dir};

use self::client::Client;

/// A workspace's overlay as the daemon opens it for NFS: its state in a store on the disk,
/// each change logged before its call answers.
pub type TestOverlay = StoreOverlay<RealEnv, LocalMeta<RealEnv>>;
/// A workspace's core.
pub type TestVfs = Vfs<RealEnv, MemSource, TestOverlay>;
/// Its server.
pub type TestServer = Server<RealEnv, MemSource, TestOverlay>;

/// The daemon's user, owner of every inode.
pub const USER: Owner = Owner {
    uid: 1000,
    gid: 1000,
};
/// The salt of the workspace's handles.
pub const SALT: u64 = 0x5a17_0000_0000_0001;

/// A file of the base.
pub fn file(path: &str, data: &[u8]) -> (String, BaseItem) {
    (
        path.to_owned(),
        BaseItem::File {
            exec: false,
            data: data.to_vec(),
        },
    )
}

/// An executable file of the base.
pub fn exec(path: &str, data: &[u8]) -> (String, BaseItem) {
    (
        path.to_owned(),
        BaseItem::File {
            exec: true,
            data: data.to_vec(),
        },
    )
}

/// A link of the base.
pub fn link(path: &str, target: &str) -> (String, BaseItem) {
    (path.to_owned(), BaseItem::Link(target.as_bytes().to_vec()))
}

/// A directory of the base.
pub fn dir(path: &str) -> (String, BaseItem) {
    (path.to_owned(), BaseItem::Dir)
}

/// Where a workspace lives, to open it again after a stop or a crash.
pub struct Place {
    pub env: RealEnv,
    pub dir: PathBuf,
    pub source: MemSource,
    pub base: TreeId,
}

impl Place {
    /// A new workspace on the base of `items`, in a scratch folder.
    pub fn new(what: &str, items: &[(String, BaseItem)]) -> Self {
        let env = RealEnv::new();
        let dir = scratch_dir(&env, &format!("nfs-{what}"));
        let source = MemSource::new();
        let (base, _) = build_base(&source, items);
        Self {
            env,
            dir,
            source,
            base,
        }
    }

    /// Opens the core as the daemon does for NFS: lookups not counted, the overlay logged.
    pub async fn open(&self) -> Arc<TestVfs> {
        let overlay = StoreOverlay::open_local(self.env.clone(), &self.dir.join("ws"))
            .await
            .unwrap()
            .logged()
            .await
            .unwrap();
        let cache = FileCache::open(self.env.clone(), &self.dir.join("cache"))
            .await
            .unwrap();
        let options = Options {
            lookups: Lookups::Uncounted,
            ..Options::default()
        };
        let vfs = Vfs::open(
            self.env.clone(),
            self.source.clone(),
            overlay,
            cache,
            self.base,
            options,
        )
        .await
        .unwrap();
        Arc::new(vfs)
    }

    /// Opens the core and serves it on a free port, with `verifier` for its writes.
    pub async fn start(&self, verifier: u64, options: urd_nfs::Options) -> Running {
        self.start_on(0, verifier, options).await
    }

    /// Opens the core and serves it on `port`.
    pub async fn start_on(&self, port: u16, verifier: u64, options: urd_nfs::Options) -> Running {
        let vfs = self.open().await;
        let server = Arc::new(Server::new(self.env.clone(), vfs, SALT, verifier, options));
        let serving = server.serve(port).await.unwrap();
        Running {
            env: self.env.clone(),
            server,
            serving,
        }
    }

    /// Removes the folder.
    pub fn remove(&self) {
        remove_tree(&self.env, &self.dir);
    }
}

/// A server listening.
pub struct Running {
    pub env: RealEnv,
    pub server: Arc<TestServer>,
    pub serving: Serving,
}

impl Running {
    /// The port it listens on.
    pub fn port(&self) -> u16 {
        self.serving.port()
    }

    /// A client connected to it, calling as the owner.
    pub async fn client(&self) -> Client<StreamOf<RealEnv>> {
        connect(&self.env, self.port()).await
    }

    /// A client connected to it, calling as `uid` and `gid`.
    pub async fn client_as(&self, uid: u32, gid: u32) -> Client<StreamOf<RealEnv>> {
        let stream = self
            .env
            .net()
            .connect("127.0.0.1", self.port())
            .await
            .unwrap();
        Client::new(stream, uid, gid)
    }

    /// Stops it as a crash of the daemon would: nothing synced, nothing closed. Gives the
    /// port it listened on.
    pub async fn crash(self) -> u16 {
        let port = self.port();
        self.serving.stop().await;
        let server = Arc::into_inner(self.server).expect("the server is held no more");
        drop(server);
        port
    }

    /// Stops it as the daemon does: handles closed, the core synced.
    pub async fn stop(self) -> u16 {
        let port = self.port();
        self.serving.stop().await;
        self.server.close_handles().await;
        self.server.vfs().sync().await.unwrap();
        let server = Arc::into_inner(self.server).expect("the server is held no more");
        drop(server);
        port
    }
}

/// A client of the server on `port`, calling as the owner.
pub async fn connect(env: &RealEnv, port: u16) -> Client<StreamOf<RealEnv>> {
    let stream = env.net().connect("127.0.0.1", port).await.unwrap();
    Client::new(stream, USER.uid, USER.gid)
}
