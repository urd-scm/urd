//! What the tests of the server share: scratch folders, a server on the loopback, and
//! changesets made by hand.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test helpers, each test file uses a part of them, and they may panic on bad fixtures"
)]

pub mod cut;
pub mod keys;
pub mod signin;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};

use tokio::sync::oneshot;
use urd_auth::{Op, Repos, Token};
use urd_engine::{RepoApi, WorkspaceName};
use urd_env::{EntryKind, Env, File as _, Fs, Listener, Net, OpenOptions, RealEnv};
use urd_rpc::RemoteClient;
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind, Person, Timestamp};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::RepoPath;
use urdd::{AdminClient, Config, Options, Revocations, Server, folder, tokens};

/// Runs `future` to its end on a runtime of its own, with the real network and disk.
pub fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

/// A new, empty directory under the system's temporary directory, removed when dropped.
pub struct Scratch {
    pub dir: PathBuf,
}

impl Scratch {
    pub fn new() -> Self {
        let env = RealEnv::new();
        let mut name = String::from("urdd-");
        for byte in &env.random_u64().unwrap().to_le_bytes()[..6] {
            write!(name, "{byte:02x}").unwrap();
        }
        let dir = std::env::temp_dir().join(name);
        env.fs().create_dir_all(&dir).unwrap();
        Self { dir }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        remove_tree(&RealEnv::new(), &self.dir);
    }
}

/// Removes `dir` and everything in it, as far as it can.
fn remove_tree(env: &RealEnv, dir: &Path) {
    let Ok(entries) = env.fs().read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = dir.join(&entry.name);
        match entry.kind {
            EntryKind::Dir => remove_tree(env, &path),
            EntryKind::File | EntryKind::Symlink | EntryKind::Other => {
                let _ = env.fs().remove_file(&path);
            }
        }
    }
    let _ = env.fs().remove_dir(dir);
}

/// Writes the file `path`.
pub fn write_file(path: &Path, bytes: &[u8]) {
    let fs = *RealEnv::new().fs();
    let file = fs.open(path, &OpenOptions::create()).unwrap();
    file.set_len(0).unwrap();
    file.write_all_at(bytes, 0).unwrap();
}

/// The bytes of the file `path`.
pub fn read_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = RealEnv::new().fs().open(path, &OpenOptions::read_only())?;
    let mut bytes = vec![0; usize::try_from(file.len()?).unwrap()];
    file.read_exact_at(&mut bytes, 0)?;
    Ok(bytes)
}

/// The limit of open files of this process, soft and hard, as Linux tells it: `None` for
/// one it does not set, or if it cannot be read. A file of `/proc` tells no length, so it is
/// read until its end.
#[cfg(target_os = "linux")]
pub fn open_files() -> (Option<u64>, Option<u64>) {
    let Ok(file) = RealEnv::new()
        .fs()
        .open(Path::new("/proc/self/limits"), &OpenOptions::read_only())
    else {
        return (None, None);
    };
    let mut text = Vec::new();
    let mut buf = [0; 4096];
    while let Ok(n @ 1..) = file.read_at(&mut buf, text.len() as u64) {
        text.extend_from_slice(&buf[..n]);
    }
    // "Max open files            1024                 524288               files"
    let text = String::from_utf8_lossy(&text);
    let line = text.lines().find(|line| line.starts_with("Max open files"));
    let mut numbers = line
        .into_iter()
        .flat_map(|line| line.split_whitespace().skip(3));
    let mut next = || numbers.next().and_then(|n| n.parse().ok());
    (next(), next())
}

/// Makes `name` a repository as the list of the repositories sees one, in the data folder
/// `dir`: a directory that holds `store/format`.
pub fn listed_repo(dir: &Path, name: &str) {
    let store = urdd::RepoName::new(name)
        .unwrap()
        .dir_in(&dir.join(folder::REPOS_DIR))
        .join(folder::STORE_DIR);
    RealEnv::new().fs().create_dir_all(&store).unwrap();
    write_file(&store.join(urd_local::FORMAT_FILE), b"1\n");
}

/// The stores of the repository `name` of the data folder `dir`, as its record places it.
pub async fn store_of(dir: &Path, name: &str) -> PathBuf {
    let name = urdd::RepoName::new(name).unwrap();
    folder::find(&RealEnv::new(), dir, &name)
        .await
        .unwrap()
        .unwrap()
        .join(folder::STORE_DIR)
}

/// A data folder in a scratch directory, made with `config`, with the repositories `repos`.
pub async fn folder_with(config: &Config, repos: &[&str]) -> (Scratch, PathBuf) {
    let scratch = Scratch::new();
    let dir = scratch.dir.join("data");
    let env = RealEnv::new();
    folder::init(&env, &dir, config).await.unwrap();
    for name in repos {
        urdd::admin::create(&env, &dir, name).await.unwrap();
    }
    (scratch, dir)
}

/// A server of a data folder on the loopback, until it is stopped.
pub struct Running {
    pub port: u16,
    pub admin_port: u16,
    /// A token of every repository, that allows every call, for a day.
    pub token: Token,
    /// What reads the list of revoked tokens again.
    pub revocations: Revocations<RealEnv>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<Result<(), urdd::ServeError>>>,
}

impl Running {
    /// Serves the data folder `dir` on free ports of the loopback.
    pub async fn start(dir: &Path) -> Self {
        Self::start_with(dir, Options::default()).await
    }

    /// As [`Running::start`], with `options`.
    pub async fn start_with(dir: &Path, options: Options) -> Self {
        let server = Server::open(RealEnv::new(), dir, options).await.unwrap();
        Self::serve(server, dir).await
    }

    /// As [`Running::start`], the syntax-tree merge of its lands in workers that run
    /// `program`, its spares started.
    pub async fn start_with_syntax(dir: &Path, program: PathBuf) -> Self {
        let server = Server::open(RealEnv::new(), dir, Options::default())
            .await
            .unwrap()
            .with_syntax(Some(program));
        server.prepare_syntax();
        Self::serve(server, dir).await
    }

    /// As [`Running::start`], known by its address on the loopback, `127.0.0.1:<port>`,
    /// written as `[login] addresses` unless its configuration names addresses of its own:
    /// a server that takes sign-ins.
    pub async fn start_known(dir: &Path) -> Self {
        let env = RealEnv::new();
        let listener = env.net().bind(0).await.unwrap();
        let admin = env.net().bind(0).await.unwrap();
        let mut config = folder::read_config(&env, dir).await.unwrap();
        if config.login.addresses.is_empty() {
            let port = listener.local_port().unwrap();
            config.login.addresses = vec![format!("127.0.0.1:{port}")];
            write_file(
                &dir.join(urdd::config::FILE_NAME),
                config.to_toml().as_bytes(),
            );
        }
        let server = Server::open(env, dir, Options::default()).await.unwrap();
        Self::serve_on(server, dir, listener, admin).await
    }

    /// Serves `server`, of the data folder `dir`, on free ports of the loopback.
    pub async fn serve(server: Server<RealEnv>, dir: &Path) -> Self {
        let env = RealEnv::new();
        let listener = env.net().bind(0).await.unwrap();
        let admin = env.net().bind(0).await.unwrap();
        Self::serve_on(server, dir, listener, admin).await
    }

    /// Serves `server`, of the data folder `dir`, on `listener` and `admin`.
    pub async fn serve_on<L: Listener, M: Listener>(
        server: Server<RealEnv>,
        dir: &Path,
        listener: L,
        admin: M,
    ) -> Self {
        let env = RealEnv::new();
        let revocations = server.revocations();
        let token = tokens::mint(
            &env,
            dir,
            "test",
            &Repos::All,
            Op::Admin,
            std::time::Duration::from_hours(24),
        )
        .await
        .unwrap();
        let (port, admin_port) = (listener.local_port().unwrap(), admin.local_port().unwrap());
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.run(listener, admin, async move {
            drop(stopped.await);
        }));
        Self {
            port,
            admin_port,
            token,
            revocations,
            stop: Some(stop),
            task: Some(task),
        }
    }

    /// The URL of the repository `name`.
    pub fn url(&self, name: &str) -> String {
        format!("http://127.0.0.1:{}/{name}", self.port)
    }

    /// A client of the repository `name`, with a token that allows every call.
    pub fn client(&self, name: &str) -> RemoteClient {
        self.bare_client(name).with_token(&self.token)
    }

    /// A client of the repository `name`, with no token.
    pub fn bare_client(&self, name: &str) -> RemoteClient {
        RemoteClient::new(&RealEnv::new(), &self.url(name)).unwrap()
    }

    /// A client of the admin service, with a token that allows every call.
    pub fn admin(&self) -> AdminClient {
        AdminClient::new(&RealEnv::new(), &format!("127.0.0.1:{}", self.admin_port))
            .unwrap()
            .with_token(&self.token)
    }

    /// Asks the server to stop, without waiting: what the stop's end is waited on with.
    pub fn stopping(mut self) -> tokio::task::JoinHandle<Result<(), urdd::ServeError>> {
        self.stop.take().unwrap().send(()).ok();
        self.task.take().unwrap()
    }

    /// Stops the server, and waits for its stop to end.
    pub async fn stop(mut self) {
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

/// Sends `request`, as it is, to `port` of the loopback, and reads the answer until the
/// server closes the connection or `wait` passes.
pub async fn raw(port: u16, request: &[u8], wait: std::time::Duration) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let env = RealEnv::new();
    let mut stream = env.net().connect("127.0.0.1", port).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut answer = Vec::new();
    let _ = tokio::time::timeout(wait, stream.read_to_end(&mut answer)).await;
    String::from_utf8_lossy(&answer).into_owned()
}

/// The default workspace.
pub fn default_workspace() -> WorkspaceName {
    WorkspaceName::default_workspace()
}

pub fn path(text: &str) -> RepoPath {
    RepoPath::new(text).unwrap()
}

/// The contents numbered `n`, of `tag`: a few bytes that say so.
pub fn content(tag: &str, n: u64) -> Vec<u8> {
    format!("{tag} {n}\n").into_bytes()
}

/// The change that writes `bytes` at a path, as a regular file.
pub fn write(bytes: &[u8]) -> FileChange {
    FileChange::Change {
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
        copy_from: None,
    }
}

/// A changeset with `parents` that writes `bytes` at `file`, at time `millis`.
pub fn changeset(parents: &[ChangesetId], file: &str, bytes: &[u8], millis: i64) -> Changeset {
    let mut changeset = Changeset::new(
        Person {
            name: "Ada".into(),
            email: "ada@example.com".into(),
        },
        Timestamp {
            millis,
            offset_minutes: 0,
        },
    );
    changeset.parents = parents.to_vec();
    changeset.file_changes = FileChanges::Inline(BTreeMap::from([(path(file), write(bytes))]));
    changeset
}

/// The bytes of a changeset on `parents` that writes each of `files`, at `millis`.
pub fn changeset_of(parents: &[ChangesetId], files: &[(&str, &[u8])], millis: i64) -> Vec<u8> {
    let mut changeset = changeset(parents, files[0].0, files[0].1, millis);
    changeset.file_changes = FileChanges::Inline(
        files
            .iter()
            .map(|(file, bytes)| (path(file), write(bytes)))
            .collect::<BTreeMap<_, _>>(),
    );
    encoded(&changeset).0
}

/// The bytes and the id of `changeset`.
pub fn encoded(changeset: &Changeset) -> (Vec<u8>, ChangesetId) {
    let bytes = changeset.to_bytes();
    let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
    (bytes, id)
}

/// Puts the contents `bytes` in `repo`, then creates a changeset of them over the head of
/// the default workspace at `version`, child of `parent`: the new head and version.
pub async fn commit<A: RepoApi>(
    repo: &A,
    parent: Option<ChangesetId>,
    version: u64,
    file: &str,
    bytes: &[u8],
    millis: i64,
) -> (ChangesetId, u64) {
    repo.put_contents(vec![bytes.to_vec()]).await.unwrap();
    let parents: Vec<ChangesetId> = parent.into_iter().collect();
    let (encoded, id) = encoded(&changeset(&parents, file, bytes, millis));
    let created = repo
        .create_changesets(&default_workspace(), vec![encoded], version)
        .await
        .unwrap();
    assert_eq!(created.head, id);
    (id, created.version)
}

/// `target` as the server checks a call, having found its repository: a repository that
/// `registry` holds by its name, by that name and its id, kept in `id`; any other target as
/// it is.
pub fn found<'a>(
    registry: &urdd::registry::Registry,
    target: urd_auth::Target<'a>,
    id: &'a mut String,
) -> urd_auth::Target<'a> {
    if let urd_auth::Target::Repo(name) = target
        && let Some(found) = registry.id_of(name)
    {
        *id = found.to_string();
        return urd_auth::Target::Known { name, id };
    }
    target
}
