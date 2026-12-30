//! Commands through the daemon of the machine: the same answers as straight from the server,
//! with the daemon holding what they read; and a daemon killed while a clone fetches leaves
//! the clone to the server, and keeps nothing wrong for the next.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use tokio::sync::oneshot;
use urd_engine::{Ref, RefName, RepoApi};
use urd_env::{EntryKind, Env, Fs, Listener, Net, RealEnv};
use urd_node::{Found, Node, NodeOptions, NodeView};
use urd_rpc::Trees;
use urd_store::MemObjects;
use urd_types::id::ChangesetId;

use super::common::{files, ok, on_loopback, person, urd_in};
use super::server::{REPO, Running};
use crate::support::{mkdir, write};

/// A daemon in the test's process, serving on the loopback until it is stopped or dropped.
pub(crate) struct Daemon {
    pub(crate) view: NodeView<RealEnv>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<Result<(), urd_node::NodeError>>>,
}

impl Daemon {
    /// A daemon whose folder is `dir`, found there once this returns.
    pub(crate) async fn start(env: &RealEnv, dir: &Path) -> Self {
        Self::start_with(env, dir, NodeOptions::default()).await
    }

    /// A daemon whose folder is `dir`, with `options`, found there once this returns.
    pub(crate) async fn start_with(env: &RealEnv, dir: &Path, options: NodeOptions) -> Self {
        let node = Node::open(env.clone(), dir, options).await.unwrap();
        let view = node.view();
        let listener = env.net().bind(0).await.unwrap();
        let port = listener.local_port().unwrap();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(node.run(listener, async move {
            drop(stopped.await);
        }));
        found(env, dir, Some(port)).await;
        Self {
            view,
            stop: Some(stop),
            task: Some(task),
        }
    }

    /// Stops the daemon, and waits for its stop to end.
    pub(crate) async fn stop(mut self) {
        self.stop.take().unwrap().send(()).ok();
        self.task.take().unwrap().await.unwrap().unwrap();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.send(()).ok();
        }
    }
}

/// Waits until a daemon is found in `dir`, on `port` if one is given.
async fn found(env: &RealEnv, dir: &Path, port: Option<u16>) -> Found {
    for _ in 0..30_000 {
        if let Some(found) = urd_node::find(env, dir).await.unwrap()
            && port.is_none_or(|port| port == found.port)
        {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("no daemon in {}", dir.display());
}

/// The variables of `vars`, with each name of `set` set to its value.
pub(crate) fn with(
    vars: &BTreeMap<String, OsString>,
    set: &[(&str, &Path)],
) -> BTreeMap<String, OsString> {
    let mut vars = vars.clone();
    for (name, value) in set {
        vars.insert((*name).to_owned(), value.as_os_str().to_owned());
    }
    vars
}

/// Makes a repository in `top` with `count` files in a few directories, published to
/// `server` as `main`.
pub(crate) async fn published(
    env: &RealEnv,
    top: &Path,
    vars: &BTreeMap<String, OsString>,
    server: &Running,
    count: usize,
) {
    mkdir(env, top).await;
    ok(env, top, vars, &["init"]).await;
    for index in 0..count {
        let path = top
            .join(format!("dir{}", index % 7))
            .join(format!("file{index}.txt"));
        let mut text = format!("the file {index}\n");
        text.push_str(&"a line of the file, the same in each\n".repeat(index % 50));
        write(env, &path, text.as_bytes()).await;
    }
    ok(env, top, vars, &["commit", "-m", "the files"]).await;
    ok(env, top, vars, &["remote", "add", "origin", &server.url()]).await;
    let login = urd_in(
        env,
        top,
        vars,
        &["login", "origin", "--token"],
        server.write.as_str().as_bytes(),
    )
    .await;
    assert_eq!(login.exit, urd_cli::Exit::Ok, "{login:?}");
    ok(env, top, vars, &["publish"]).await;
}

/// The origin of `server`, as the daemon names it.
fn origin(server: &Running) -> String {
    format!("http://127.0.0.1:{}", server.port)
}

/// Waits until the daemon of `view` knows `main` of `mono` on `server` at `head`, if one is
/// given, or at any head; its watch tells it in its own time.
pub(crate) async fn knows_main(
    view: &NodeView<RealEnv>,
    server: &Running,
    head: Option<ChangesetId>,
) -> Ref {
    for _ in 0..5000 {
        let refs = view.refs(&origin(server), "mono").unwrap_or_default();
        let main = refs.into_iter().find(|(name, now)| {
            name.as_str() == "main" && head.is_none_or(|head| head == now.head)
        });
        if let Some((_, main)) = main {
            return main;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("the daemon never knew main at {head:?}");
}

#[test]
fn commands_through_a_daemon_answer_as_straight_from_the_server() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let a = root.join("a");
        published(&env, &a, &vars, &server, 40).await;
        let node_dir = root.join("node");
        let daemon = Daemon::start(&env, &node_dir).await;
        let through = with(&vars, &[("URD_NODE_DIR", &node_dir)]);
        // Turned off, a command goes to the server even with a daemon named.
        let off = with(
            &vars,
            &[("URD_NODE_DIR", &node_dir), ("URD_NODE", Path::new("off"))],
        );

        ok(
            &env,
            &root,
            &off,
            &[
                "clone",
                "--materialized",
                "--ref",
                "main",
                &server.url(),
                "d",
            ],
        )
        .await;
        let held = daemon.view.refs(&origin(&server), "mono");
        assert!(held.is_none(), "a command turned off reached the daemon");
        ok(
            &env,
            &root,
            &through,
            &[
                "clone",
                "--materialized",
                "--ref",
                "main",
                &server.url(),
                "n",
            ],
        )
        .await;
        let (d, n) = (root.join("d"), root.join("n"));
        assert_eq!(files(&env, &n).await, files(&env, &a).await);
        assert_eq!(files(&env, &n).await, files(&env, &d).await);

        let lines: [&[&str]; 9] = [
            &["log"],
            &["log", "--json"],
            &["show", "@", "--json"],
            &["ls", "@", "--recursive"],
            &["cat", "@:dir3/file10.txt"],
            &["refs"],
            &["refs", "--json"],
            &["status"],
            &["diff", "--from", "@", "--to", "main"],
        ];
        for line in lines {
            let direct = ok(&env, &d, &off, line).await;
            let answered = ok(&env, &n, &through, line).await;
            assert_eq!(answered, direct, "urd {line:?}");
        }
        // The daemon watches the refs the commands read, and holds what they read.
        let main = knows_main(&daemon.view, &server, None).await;
        assert!(
            daemon
                .view
                .holds(&origin(&server), REPO, main.head.hash())
                .await
        );

        // Both clones follow `main`: a commit in one moves it on the server, the move
        // reaches the daemon, and a sync through it moves the other's files.
        write(&env, &d.join("dir1/new.txt"), b"a new file\n").await;
        ok(&env, &d, &off, &["commit", "-m", "a new file"]).await;
        let moved = server
            .client()
            .reference(&RefName::new("main").unwrap())
            .await
            .unwrap()
            .unwrap();
        knows_main(&daemon.view, &server, Some(moved.head)).await;
        ok(&env, &n, &through, &["sync"]).await;
        assert_eq!(files(&env, &n).await, files(&env, &d).await);

        daemon.stop().await;
        server.stop().await;
    });
}

/// `urd node` as a process of its own, killed when dropped.
struct Process(Child);

impl Process {
    /// Starts `urd node` on the folder `dir`, and waits until it is found there.
    #[allow(
        clippy::disallowed_methods,
        reason = "the daemon is killed as a process, which is what the test tests"
    )]
    async fn start(env: &RealEnv, dir: &Path) -> (Self, Found) {
        let child = Command::new(env!("CARGO_BIN_EXE_urd"))
            .arg("node")
            .env("URD_NODE_DIR", dir)
            .env_remove("URD_NODE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut process = Self(child);
        for _ in 0..30_000 {
            // Found, and listening: the port of a file is served once the daemon answers on it.
            if let Some(found) = urd_node::find(env, dir).await.unwrap()
                && env.net().connect("127.0.0.1", found.port).await.is_ok()
            {
                return (process, found);
            }
            if let Some(status) = process.0.try_wait().unwrap() {
                panic!("urd node ended: {status}");
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("urd node never served {}", dir.display());
    }

    /// Kills the daemon, and waits for its end.
    fn kill(&mut self) {
        // It may have ended already; then there is nothing to kill.
        let _ = self.0.kill();
        self.0.wait().unwrap();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The bytes of the files under `dir`, counted; 0 if there is no such folder.
fn size(env: &RealEnv, dir: &Path) -> u64 {
    let Ok(entries) = env.fs().read_dir(dir) else {
        return 0;
    };
    entries
        .into_iter()
        .map(|entry| {
            let path = dir.join(&entry.name);
            match entry.kind {
                EntryKind::Dir => size(env, &path),
                _ => env.fs().metadata(&path).map_or(0, |meta| meta.len),
            }
        })
        .sum()
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn the_status_of_the_daemon_says_why_its_moves_go_without_the_syntax_step() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let node_dir = root.join("node");
        let through = with(&vars, &[("URD_NODE_DIR", &node_dir)]);
        let status = || super::common::urd(&env, &root, &through, &["node", "status", "--json"]);

        // `urd node` starts its workers from its own program: they run.
        let (mut process, _) = Process::start(&env, &node_dir).await;
        let ran = status().await;
        assert_eq!(ran.exit, urd_cli::Exit::Ok, "{ran:?}");
        assert!(ran.out.contains(r#""mounts":[]"#), "{ran:?}");
        assert!(!ran.out.contains("syntax_off"), "{ran:?}");
        process.kill();

        // A program that can't run: the status says so, as the daemon's log does.
        let options = NodeOptions::default()
            .with_mounts(true)
            .with_syntax_worker(PathBuf::from("/nonexistent/urd"));
        let daemon = Daemon::start_with(&env, &node_dir, options).await;
        let ran = status().await;
        assert!(
            ran.out.contains(
                r#""syntax_off":"the program of the syntax workers can't run: entity not found""#
            ),
            "{ran:?}"
        );
        let text = ok(&env, &root, &through, &["node", "status"]).await;
        assert!(
            text.contains("its moves merge without the syntax step: the program of the syntax workers can't run"),
            "{text}"
        );
        daemon.stop().await;
        server.stop().await;
    });
}

#[test]
fn a_daemon_killed_while_a_clone_fetches_leaves_the_clone_to_the_server() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let a = root.join("a");
        published(&env, &a, &vars, &server, 1500).await;
        let node_dir = root.join("node");
        let through = with(&vars, &[("URD_NODE_DIR", &node_dir)]);
        let cache: PathBuf = urd_node::cache_dir(&node_dir, &origin(&server));

        let (mut process, _) = Process::start(&env, &node_dir).await;
        // The daemon is killed once it keeps what the clone fetches, or after a while; the
        // clone must give the files whenever it dies.
        let url = server.url();
        let line = ["clone", "--materialized", &url, "b"];
        let clone = ok(&env, &root, &through, &line);
        let killer = async {
            let mut first = None;
            for _ in 0..1000 {
                let now = size(&env, &cache);
                match first {
                    None if now > 0 => first = Some(now),
                    Some(first) if now > first => break,
                    _ => {}
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            process.kill();
        };
        tokio::join!(clone, killer);
        assert_eq!(files(&env, &root.join("b")).await, files(&env, &a).await);

        // Started again, the daemon serves only whole, checked objects from what it kept.
        let (_process, found) = Process::start(&env, &node_dir).await;
        let direct = server.client();
        let main = RefName::new("main").unwrap();
        let head = direct.reference(&main).await.unwrap().unwrap().head;
        let root_tree = direct.root_tree(head).await.unwrap();
        let objects = urd_node::client(&env, &found, &url)
            .unwrap()
            .with_token(&server.read)
            .objects();
        let fetched = objects
            .fetch(root_tree, &MemObjects::new(), Trees::Auto)
            .await;
        assert!(fetched.is_ok(), "{fetched:?}");
        ok(
            &env,
            &root,
            &through,
            &["clone", "--materialized", &url, "c"],
        )
        .await;
        assert_eq!(files(&env, &root.join("c")).await, files(&env, &a).await);
        server.stop().await;
    });
}

#[test]
fn a_second_daemon_on_a_folder_is_refused() {
    on_loopback(|env, root, server| async move {
        let node_dir = root.join("node");
        let daemon = Daemon::start(&env, &node_dir).await;
        let vars = with(
            &person(&root.join("home"), false),
            &[("URD_NODE_DIR", &node_dir)],
        );
        mkdir(&env, &root).await;
        let ran = super::common::urd(&env, &root, &vars, &["node", "--json"]).await;
        assert_eq!(ran.exit, urd_cli::Exit::Retry, "{ran:?}");
        assert!(ran.out.contains(r#""code":"in-use""#), "{ran:?}");
        // The daemon that serves is left alone.
        found(&env, &node_dir, None).await;
        daemon.stop().await;
        server.stop().await;
    });
}

#[test]
fn the_status_of_the_daemon_shows_what_its_caches_take_and_their_bound() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let a = root.join("a");
        published(&env, &a, &vars, &server, 40).await;
        let node_dir = root.join("node");
        let through = with(&vars, &[("URD_NODE_DIR", &node_dir)]);
        let status = |vars: BTreeMap<String, OsString>| {
            let (env, root) = (env.clone(), root.clone());
            async move {
                let ran =
                    super::common::urd(&env, &root, &vars, &["node", "status", "--json"]).await;
                assert_eq!(ran.exit, urd_cli::Exit::Ok, "{ran:?}");
                ran.out
            }
        };
        // No daemon, nothing cached: the bound a daemon would have.
        let bounded = with(&through, &[("URD_NODE_CACHE_LIMIT", Path::new("3 MiB"))]);
        let out = status(bounded.clone()).await;
        let dir = node_dir.display().to_string().replace('\\', "\\\\");
        assert_eq!(
            out,
            format!(
                "{{\"schema\":\"urd.node.status.v1\",\"dir\":\"{dir}\",\"port\":null,\"bytes\":0,\
                 \"caches\":0,\"files\":0,\"limit\":3145728,\"redirected\":0,\"mounts\":[]}}\n"
            )
        );

        // A daemon that cached a clone: its bound, what its cache takes.
        let daemon = Daemon::start(&env, &node_dir).await;
        let url = server.url();
        ok(
            &env,
            &root,
            &through,
            &["clone", "--materialized", &url, "b"],
        )
        .await;
        let out = status(bounded).await;
        assert!(out.contains(r#""schema":"urd.node.status.v1""#), "{out}");
        assert!(!out.contains(r#""port":null"#), "{out}");
        assert!(
            out.contains(r#""caches":1,"files":0,"limit":10737418240,"redirected":0,"#),
            "{out}"
        );
        assert!(!out.contains(r#""bytes":0,"#), "{out}");
        let text = ok(&env, &root, &through, &["node", "status"]).await;
        assert!(text.starts_with("a daemon serves "), "{text}");
        assert!(
            text.contains(" of at most 10.0 GiB, in 1 cache\n"),
            "{text}"
        );
        daemon.stop().await;

        // A size that says nothing is refused.
        let wrong = with(&through, &[("URD_NODE_CACHE_LIMIT", Path::new("lots"))]);
        let ran = super::common::urd(&env, &root, &wrong, &["node", "status", "--json"]).await;
        assert_eq!(ran.exit, urd_cli::Exit::Error, "{ran:?}");
        assert!(ran.out.contains(r#""code":"usage""#), "{ran:?}");
        server.stop().await;
    });
}

#[cfg(not(target_os = "linux"))]
#[test]
fn a_virtual_clone_is_refused_elsewhere_than_linux_with_a_hint_of_a_materialized_one() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 3).await;
        let ran =
            super::common::urd(&env, &root, &vars, &["clone", &server.url(), "v", "--json"]).await;
        assert_eq!(ran.exit, urd_cli::Exit::Error, "{ran:?}");
        assert!(ran.out.contains(r#""code":"usage""#), "{ran:?}");
        assert!(ran.out.contains("--materialized"), "{ran:?}");
        assert!(env.fs().metadata(&root.join("v")).is_err());
    });
}
