//! A server of repositories, `urdd`, in the test's process: on the loopback over the real
//! disk and network, or as a host of a simulation.

#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test helpers, each test uses a part of them, and they may panic on bad fixtures"
)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::oneshot;
use urd_auth::{Op, Repos, Token};
use urd_env::{Env, File as _, Fs as _, Listener, Net, OpenOptions, RealEnv};
use urd_rpc::RemoteClient;
use urdd::{Config, Options, Server, admin, folder, tokens};

/// The repository every test publishes to and clones from.
pub(crate) const REPO: &str = "mono";

/// A data folder of one repository, [`REPO`], made at `dir` on `env`'s disk; a folder
/// there already is taken as it is.
pub(crate) async fn data_folder<E: Env>(env: &E, dir: &Path) {
    match folder::init(env, dir, &Config::default()).await {
        Ok(()) | Err(urdd::FolderError::Exists { .. }) => {}
        Err(error) => panic!("can't make the data folder: {error}"),
    }
    match admin::create(env, dir, REPO).await {
        Ok(_) | Err(urdd::CommandError::Create(urdd::CreateError::Exists { .. })) => {}
        Err(error) => panic!("can't make the repository: {error}"),
    }
}

/// Makes the data folder at `dir` known by `127.0.0.1:<port>` alone, as
/// `[login] addresses`: the address its clients on the loopback call it by.
async fn known_at<E: Env>(env: &E, dir: &Path, port: u16) {
    let mut config = folder::read_config(env, dir).await.unwrap();
    config.login.addresses = vec![format!("127.0.0.1:{port}")];
    let file = dir.join(urdd::config::FILE_NAME);
    let (fs, text) = (env.fs().clone(), config.to_toml());
    env.blocking(move || {
        let out = fs.open(&file, &OpenOptions::create())?;
        out.set_len(0)?;
        out.write_all_at(text.as_bytes(), 0)
    })
    .await
    .unwrap();
}

/// A token of the data folder at `dir`, for `op` on every repository, for a day.
pub(crate) async fn token<E: Env>(env: &E, dir: &Path, op: Op) -> Token {
    token_of(env, dir, "ada", op).await
}

/// A token of the data folder at `dir` for the user `user`, for `op` on every repository,
/// for a day.
pub(crate) async fn token_of<E: Env>(env: &E, dir: &Path, user: &str, op: Op) -> Token {
    tokens::mint(env, dir, user, &Repos::All, op, Duration::from_hours(24))
        .await
        .unwrap()
}

/// A server of a data folder on the loopback of the real network, until it is stopped or
/// dropped.
pub(crate) struct Running {
    /// The port it serves on.
    pub(crate) port: u16,
    /// The data folder.
    pub(crate) dir: PathBuf,
    /// A token that writes every repository.
    pub(crate) write: Token,
    /// A token that only reads.
    pub(crate) read: Token,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<Result<(), urdd::ServeError>>>,
}

impl Running {
    /// Makes a data folder of [`REPO`] in `dir`, and serves it on free ports of the loopback,
    /// known by its address there, `127.0.0.1:<port>`, as `[login] addresses`, so that it
    /// takes sign-ins. Runs on the current runtime, which must be able to run it while the
    /// test waits.
    pub(crate) async fn start(dir: &Path) -> Self {
        let env = RealEnv::new();
        data_folder(&env, dir).await;
        let write = token(&env, dir, Op::Write).await;
        let read = token(&env, dir, Op::Read).await;
        let listener = env.net().bind(0).await.unwrap();
        let admin = env.net().bind(0).await.unwrap();
        let port = listener.local_port().unwrap();
        known_at(&env, dir, port).await;
        let server = Server::open(env.clone(), dir, Options::default())
            .await
            .unwrap();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.run(listener, admin, async move {
            drop(stopped.await);
        }));
        Self {
            port,
            dir: dir.to_path_buf(),
            write,
            read,
            stop: Some(stop),
            task: Some(task),
        }
    }

    /// The URL of [`REPO`].
    pub(crate) fn url(&self) -> String {
        format!("http://127.0.0.1:{}/{REPO}", self.port)
    }

    /// A client of [`REPO`], with the token that writes.
    pub(crate) fn client(&self) -> RemoteClient {
        RemoteClient::new(&RealEnv::new(), &self.url())
            .unwrap()
            .with_token(&self.write)
    }

    /// Stops the server, and waits for its stop to end.
    pub(crate) async fn stop(mut self) {
        self.stop.take().unwrap().send(()).ok();
        self.task.take().unwrap().await.unwrap().unwrap();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.send(()).ok();
        }
    }
}

/// The name of the server's host in a simulation.
pub(crate) const HOST: &str = "server";

/// The port the server serves on in a simulation.
pub(crate) const PORT: u16 = 7700;

/// The port of its admin service in a simulation.
pub(crate) const ADMIN_PORT: u16 = 7701;

/// The URL of [`REPO`] in a simulation.
pub(crate) fn sim_url() -> String {
    format!("http://{HOST}:{PORT}/{REPO}")
}

/// What the server's host of a simulation shares with the test: the tokens it minted.
#[derive(Clone, Default)]
pub(crate) struct Minted(Arc<Mutex<Option<(Token, Token)>>>);

impl Minted {
    /// The tokens that write and that read, once the server minted them.
    pub(crate) async fn wait(&self) -> (Token, Token) {
        loop {
            if let Some(tokens) = self.0.lock().unwrap().clone() {
                return tokens;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

/// The software of the server's host of a simulation, at each boot: makes the data folder
/// and its repository the first time, mints the tokens once, and serves until the host
/// stops.
pub(crate) async fn sim_server<E: Env>(env: E, minted: Minted) -> std::io::Result<()> {
    let dir = PathBuf::from("/data");
    data_folder(&env, &dir).await;
    let none = minted.0.lock().unwrap().is_none();
    if none {
        let write = token(&env, &dir, Op::Write).await;
        let read = token(&env, &dir, Op::Read).await;
        *minted.0.lock().unwrap() = Some((write, read));
    }
    let server = Server::open(env.clone(), &dir, Options::default())
        .await
        .map_err(std::io::Error::other)?;
    let listener = env.net().bind(PORT).await?;
    let admin = env.net().bind(ADMIN_PORT).await?;
    server
        .run(listener, admin, std::future::pending())
        .await
        .map_err(std::io::Error::other)
}
