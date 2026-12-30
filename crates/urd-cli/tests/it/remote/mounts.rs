//! Virtual working copies, which the daemon of the machine mounts: a clone lists without
//! fetching a content and reads each once, a second one of the repository from the daemon's
//! cache; its status is the status of a materialized clone with the same changes, also since
//! an earlier one; the commands that don't work in one yet refuse; a region the user doesn't
//! read is left out; a crash of the daemon leaves a dead mount that its next start mounts
//! again with its changes; one that is not mounted refuses, rather than leave the commands
//! to a working copy around it, and a command run as its daemon starts waits until it
//! mounted it again; an unmount leaves nothing mounted, and the folder empty;
//! and the daemon fetches with the token its user keeps now, so that a logout ends its
//! access, a token an older daemon kept in a record serving only until the user's own is
//! seen.
//!
//! They mount through the kernel without privileges, so they need `/dev/fuse` and
//! `fusermount3`: they are skipped without, and fail instead with
//! `URD_FUSE_MOUNT_TESTS=required`, as in CI.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests look at a mount through the kernel, as a program does, and start and \
              kill a daemon as a process"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::future::Future;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::Value;
use urd_auth::{Op, Token};
use urd_cli::Exit;
use urd_env::{Env, Net, RealEnv};
use urd_node::NodeOptions;

use super::common::{ok, person, urd, urd_in};
use super::node::{Daemon, published, with};
use super::server::{Running, data_folder, token_of};
use crate::support::{Ran, mkdir, snapshot, write};

/// A person's variables.
pub(crate) type Vars = BTreeMap<String, OsString>;

/// Whether mounts can be made here: skips (printing why) or fails, as
/// `URD_FUSE_MOUNT_TESTS=required` asks.
pub(crate) fn can_mount() -> bool {
    let missing = if !Path::new("/dev/fuse").exists() {
        Some("there is no /dev/fuse")
    } else if Command::new("fusermount3").arg("-V").output().is_err() {
        Some("fusermount3 is not installed (package fuse3)")
    } else {
        None
    };
    let Some(missing) = missing else {
        return true;
    };
    assert!(
        std::env::var_os("URD_FUSE_MOUNT_TESTS").is_none_or(|v| v != "required"),
        "mount tests are required, but {missing}"
    );
    eprintln!("skipped: {missing}");
    false
}

/// Held by each test that mounts: one at a time, so that a process one starts can't hold
/// the files of another's mount while it forks.
pub(crate) fn one_at_a_time() -> MutexGuard<'static, ()> {
    static MOUNTS: Mutex<()> = Mutex::new(());
    MOUNTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A new folder under the build's folder for tests: when dropped, what is mounted under it
/// is unmounted, lazily, and it is removed.
pub(crate) struct Scratch(pub(crate) PathBuf);

impl Scratch {
    fn new(what: &str) -> Self {
        let env = RealEnv::new();
        let mut name = format!("urd-mounts-{what}-");
        for byte in &env.random_u64().unwrap().to_le_bytes()[..5] {
            write!(name, "{byte:02x}").unwrap();
        }
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for top in mounted_under(&self.0) {
            let _ = Command::new("fusermount3")
                .arg("-u")
                .arg("-z")
                .arg(&top)
                .stderr(Stdio::null())
                .status();
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The mount points under `dir`, as the process's table of mounts names them.
pub(crate) fn mounted_under(dir: &Path) -> Vec<PathBuf> {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    table
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .map(|point| PathBuf::from(point.replace("\\040", " ")))
        .filter(|point| point.starts_with(dir))
        .collect()
}

/// Whether `top` is a mount point.
pub(crate) fn is_mounted(top: &Path) -> bool {
    mounted_under(top).iter().any(|point| point == top)
}

/// Runs `test` on a runtime of several threads, with the real disk and network, in a new
/// scratch folder under the build's, with a server of the repository `mono` on the loopback;
/// unless mounts can't be made here.
pub(crate) fn on_mounts<F, Fut>(what: &str, test: F)
where
    F: FnOnce(RealEnv, PathBuf, Running) -> Fut,
    Fut: Future<Output = ()>,
{
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    // Made before the runtime, so that it is dropped after it, as a failed test unwinds too.
    let scratch = Scratch::new(what);
    let dir = scratch.0.clone();
    let env = RealEnv::new();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let server = Running::start(&dir.join("data")).await;
        test(env, dir, server).await;
    });
    drop(runtime);
    drop(scratch);
}

/// A daemon in the test's process that mounts, its folder `dir`, whose working copies fetch
/// with the tokens the person of `vars` keeps, as `urd node` run by them does.
pub(crate) async fn mounting(env: &RealEnv, dir: &Path, vars: &Vars) -> Daemon {
    Daemon::start_with(env, dir, mount_options(vars)).await
}

/// The options of a daemon that mounts, whose working copies fetch with the tokens the
/// person of `vars` keeps.
pub(crate) fn mount_options(vars: &Vars) -> NodeOptions {
    let config = Path::new(&vars["URD_CONFIG"]);
    let tokens = config.parent().unwrap().join(urd_auth::kept::TOKENS_FILE);
    NodeOptions::default()
        .with_mounts(true)
        .with_tokens_file(tokens)
        // The daemon runs in the test's program, which is no worker of the merge by syntax
        // trees: its workers run the program `urd`.
        .with_syntax_worker(PathBuf::from(env!("CARGO_BIN_EXE_urd")))
}

/// Runs `work` on a thread that may block, as a look through the kernel at a mount does:
/// the daemon that answers it runs on the test's runtime.
pub(crate) async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work).await.unwrap()
}

/// The paths of the files and links under `top`, from it, each with what `lstat` says of its
/// kind and size, and its mode: no file read. `.urd` is left out.
pub(crate) fn listed(top: &Path) -> BTreeMap<String, (char, u64, u32)> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![(top.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            if prefix.is_empty() && name == ".urd" {
                continue;
            }
            let path = format!("{prefix}{name}");
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            let kind = if meta.is_dir() {
                dirs.push((entry.path(), format!("{path}/")));
                'd'
            } else if meta.file_type().is_symlink() {
                'l'
            } else {
                'f'
            };
            let size = if meta.is_dir() { 0 } else { meta.len() };
            found.insert(path, (kind, size, meta.permissions().mode() & 0o100));
        }
    }
    found
}

/// The document `json`.
pub(crate) fn doc(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|error| panic!("{error}: {json}"))
}

/// Checks that `ran` failed with `code` and `exit`, and gives its document.
pub(crate) fn failed(ran: &Ran, code: &str, exit: Exit) -> Value {
    assert_eq!(ran.exit, exit, "{ran:?}");
    let failure = doc(&ran.out);
    assert_eq!(failure["code"], code, "{ran:?}");
    failure
}

/// The id at its daemon of the virtual working copy at `top`, from its `.urd/mount`.
pub(crate) async fn workspace_of(top: &Path) -> String {
    let path = top.join(".urd").join("mount");
    let text = blocking(move || fs::read_to_string(path).unwrap()).await;
    let mount = doc(&text);
    assert_eq!(mount["schema"], "urd.mount.v1", "{text}");
    mount["workspace"].as_str().unwrap().to_owned()
}

/// What the daemon of the folder `node` says of the working copy it keeps at `top`, once it
/// mounted again those it keeps.
pub(crate) async fn kept_at(
    env: &RealEnv,
    node: &Path,
    top: &Path,
) -> urd_proto::node::v1::Workspace {
    let found = urd_node::find(env, node).await.unwrap().unwrap();
    // Answered once the daemon mounted again what it keeps.
    let listed = urd_node::control(env, &found)
        .unwrap()
        .list()
        .await
        .unwrap();
    listed
        .into_iter()
        .find(|workspace| Path::new(&workspace.top) == top)
        .unwrap_or_else(|| panic!("the daemon keeps no working copy at {}", top.display()))
}

/// Waits until the daemon of the folder `node`, just started, mounted again the working
/// copies it keeps, and checks that `top` is one of them, mounted: a command in a folder
/// that is not would look for a working copy in the folders above it.
pub(crate) async fn up(env: &RealEnv, node: &Path, top: &Path) {
    let kept = kept_at(env, node, top).await;
    assert!(
        kept.mounted,
        "{} did not mount: {}",
        top.display(),
        kept.error
    );
    assert!(is_mounted(top), "{} is not mounted", top.display());
}

/// The names in the folder `dir`, sorted.
pub(crate) async fn names_in(dir: &Path) -> Vec<String> {
    let dir = dir.to_path_buf();
    let mut names: Vec<String> = blocking(move || {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    })
    .await;
    names.sort();
    names
}

/// The changes of the document of a status, without what can differ between a virtual
/// working copy and a materialized one: nothing.
pub(crate) fn changes(status: &Value) -> Value {
    status["changes"].clone()
}

/// Makes the same changes in the working copy `top`: one file changed, one added in a new
/// folder, one removed, one made executable, and a link added.
pub(crate) fn change(top: &Path) {
    fs::write(top.join("dir1").join("file1.txt"), b"another text\n").unwrap();
    fs::create_dir_all(top.join("new")).unwrap();
    fs::write(top.join("new").join("added.txt"), b"added\n").unwrap();
    fs::remove_file(top.join("dir2").join("file2.txt")).unwrap();
    let exec = top.join("dir3").join("file3.txt");
    let mut mode = fs::metadata(&exec).unwrap().permissions();
    mode.set_mode(mode.mode() | 0o111);
    fs::set_permissions(&exec, mode).unwrap();
    std::os::unix::fs::symlink("dir1/file1.txt", top.join("link")).unwrap();
}

#[test]
fn a_virtual_clone_lists_without_fetching_reads_each_file_once_and_shares_the_cache() {
    on_mounts("fetch", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 40).await;
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let cloned = ok(&env, &root, &vars, &["clone", &server.url(), "v", "--json"]).await;
        let cloned = doc(&cloned);
        assert_eq!(cloned["schema"], "urd.clone.v1", "{cloned}");
        assert_eq!(cloned["mounted"], true, "{cloned}");
        assert_eq!(cloned["written"], 0, "{cloned}");
        let top = root.join("v");
        assert!(is_mounted(&top));
        let id = workspace_of(&top).await;
        let stats = daemon.view.workspace_stats(&id).await.unwrap();

        // Every name and size, and no content.
        let at = top.clone();
        let shown = blocking(move || listed(&at)).await;
        assert_eq!(shown.values().filter(|(kind, ..)| *kind == 'f').count(), 40);
        assert_eq!(stats.contents.load(Ordering::Relaxed), 0);

        // A read fetches its content once.
        let path = top.join("dir5").join("file12.txt");
        let read = path.clone();
        let bytes = blocking(move || (fs::read(&read).unwrap(), fs::read(&read).unwrap())).await;
        assert_eq!(bytes.0, bytes.1);
        assert!(bytes.0.starts_with(b"the file 12\n"));
        assert_eq!(stats.contents.load(Ordering::Relaxed), 1);
        let fetched = stats.fetched.load(Ordering::Relaxed);
        assert!(fetched >= 1, "{fetched}");

        // A second working copy of the repository reads it from the daemon's cache.
        ok(&env, &root, &vars, &["clone", &server.url(), "w"]).await;
        let second = workspace_of(&root.join("w")).await;
        let other = daemon.view.workspace_stats(&second).await.unwrap();
        let again = root.join("w").join("dir5").join("file12.txt");
        let bytes2 = blocking(move || fs::read(again).unwrap()).await;
        assert_eq!(bytes2, bytes.0);
        assert_eq!(other.fetched.load(Ordering::Relaxed), 0);

        // The daemon lists both.
        let listing = doc(&ok(&env, &root, &vars, &["node", "status", "--json"]).await);
        let tops: Vec<&str> = listing["mounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|mount| mount["top"].as_str().unwrap())
            .collect();
        let (v, w) = (
            top.display().to_string(),
            root.join("w").display().to_string(),
        );
        assert_eq!(tops, [v.as_str(), w.as_str()], "{listing}");

        for at in ["v", "w"] {
            ok(&env, &root, &vars, &["unmount", at]).await;
            assert!(!is_mounted(&root.join(at)));
        }
        daemon.stop().await;
    });
}

#[test]
fn the_status_of_a_virtual_working_copy_is_a_materialized_clone_s_also_since_a_token() {
    on_mounts("status", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 30).await;
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let line = |dir: &'static str, materialized: bool| {
            let mut line = vec!["clone", "--ref", "main", dir];
            if materialized {
                line.push("--materialized");
            }
            line
        };
        let url = server.url();
        let mut virtual_line = line("v", false);
        virtual_line.insert(1, &url);
        let mut materialized_line = line("m", true);
        materialized_line.insert(1, &url);
        ok(&env, &root, &vars, &virtual_line).await;
        ok(&env, &root, &vars, &materialized_line).await;
        let (v, m) = (root.join("v"), root.join("m"));

        // The same files, with the same kinds and sizes.
        let (at_v, at_m) = (v.clone(), m.clone());
        let (shown_v, shown_m) = blocking(move || (listed(&at_v), listed(&at_m))).await;
        assert_eq!(shown_v, shown_m);

        let status = |top: PathBuf| {
            let (env, vars) = (env.clone(), vars.clone());
            async move { doc(&ok(&env, &top, &vars, &["status", "--json"]).await) }
        };
        let first = status(v.clone()).await;
        assert_eq!(first["changes"], Value::Array(Vec::new()), "{first}");
        let token = first["token"].as_str().unwrap().to_owned();

        let (at_v, at_m) = (v.clone(), m.clone());
        blocking(move || {
            change(&at_v);
            change(&at_m);
        })
        .await;
        let (of_v, of_m) = (status(v.clone()).await, status(m.clone()).await);
        assert_eq!(of_v["head"], of_m["head"]);
        assert_eq!(changes(&of_v), changes(&of_m), "{of_v}\n{of_m}");
        assert_eq!(of_v["changes"].as_array().unwrap().len(), 5, "{of_v}");
        let text = ok(&env, &v, &vars, &["status"]).await;
        assert_eq!(text, ok(&env, &m, &vars, &["status"]).await);

        // Since the first status, every change; since the last, only what changed after.
        let since = ["status", "--json", "--since", &token];
        let all = doc(&ok(&env, &v, &vars, &since).await);
        assert_eq!(all["complete"], true, "{all}");
        assert_eq!(changes(&all), changes(&of_v));
        let later = of_v["token"].as_str().unwrap().to_owned();
        let at_v = v.clone();
        blocking(move || fs::write(at_v.join("dir4").join("file4.txt"), b"later\n").unwrap()).await;
        let since = ["status", "--json", "--since", &later];
        let after = doc(&ok(&env, &v, &vars, &since).await);
        let paths: Vec<&str> = after["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|change| change["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["dir4/file4.txt"], "{after}");

        // `--since` is a virtual working copy's.
        let ran = urd(&env, &m, &vars, &["status", "--json", "--since", &later]).await;
        failed(&ran, "usage", Exit::Error);

        // The commands that don't work in one yet refuse, from the top and below it.
        for line in [&["log"][..], &["show"]] {
            let mut json = line.to_vec();
            json.push("--json");
            for cwd in [v.clone(), v.join("dir1")] {
                let ran = urd(&env, &cwd, &vars, &json).await;
                let failure = failed(&ran, "virtual-working-copy", Exit::Error);
                assert_eq!(
                    failure["details"]["top"],
                    v.display().to_string(),
                    "{failure}"
                );
            }
        }

        // Its changes keep it mounted, unless they are discarded.
        let ran = urd(&env, &v, &vars, &["unmount", "--json"]).await;
        let failure = failed(&ran, "uncommitted-changes", Exit::Error);
        assert_eq!(failure["details"]["changes"], 6, "{failure}");
        assert!(is_mounted(&v));
        let unmounted =
            doc(&ok(&env, &root, &vars, &["unmount", "v", "--discard", "--json"]).await);
        assert_eq!(unmounted["schema"], "urd.unmount.v1", "{unmounted}");
        assert_eq!(unmounted["discarded"], 6, "{unmounted}");
        assert!(!is_mounted(&v));
        let at_v = v.clone();
        let left = blocking(move || fs::read_dir(at_v).map_or(0, Iterator::count)).await;
        assert_eq!(left, 0);
        daemon.stop().await;
    });
}

#[test]
fn a_virtual_clone_without_a_daemon_is_refused() {
    super::common::on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 3).await;
        let node = root.join("no-node");
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let ran = urd(&env, &root, &vars, &["clone", &server.url(), "v", "--json"]).await;
        let failure = failed(&ran, "no-daemon", Exit::Error);
        assert_eq!(failure["details"]["dir"], node.display().to_string());
        let mut off = vars.clone();
        off.insert("URD_NODE".to_owned(), OsString::from("off"));
        let ran = urd(&env, &root, &off, &["clone", &server.url(), "v", "--json"]).await;
        let failure = failed(&ran, "no-daemon", Exit::Error);
        assert_eq!(failure["details"]["dir"], Value::Null);
        // Nothing is made.
        assert!(!root.join("v").exists());
    });
}

/// The variables of `name`, logged in with a token of theirs for `op`, in a home of their
/// own under `root`, with a daemon of their own, of the folder `node-<name>`.
async fn someone(env: &RealEnv, root: &Path, server: &Running, name: &str, op: Op) -> Vars {
    let home = root.join(format!("home-{name}"));
    let vars = person(&home, false);
    let token = token_of(env, &server.dir, name, op).await;
    let login = ["login", &server.url(), "--token"];
    let ran = urd_in(env, root, &vars, &login, token.as_str().as_bytes()).await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    with(
        &vars,
        &[("URD_NODE_DIR", &root.join(format!("node-{name}")))],
    )
}

/// The daemon of the person of `vars`, in the test's process, which mounts.
async fn daemon_of(env: &RealEnv, vars: &Vars) -> Daemon {
    mounting(env, Path::new(&vars["URD_NODE_DIR"]), vars).await
}

#[test]
fn a_region_the_user_does_not_read_is_left_out_of_the_mount() {
    on_mounts("regions", |env, root, server| async move {
        let ada = someone(&env, &root, &server, "ada", Op::Admin).await;
        let alice = someone(&env, &root, &server, "alice", Op::Write).await;
        let bob = someone(&env, &root, &server, "bob", Op::Write).await;
        let a = root.join("ada");
        mkdir(&env, &a).await;
        ok(&env, &a, &ada, &["init"]).await;
        write(&env, &a.join("src").join("lib.rs"), b"pub fn one() {}\n").await;
        write(&env, &a.join("secret").join("key.txt"), b"the key\n").await;
        ok(&env, &a, &ada, &["commit", "-m", "one"]).await;
        ok(&env, &a, &ada, &["remote", "add", "origin", &server.url()]).await;
        ok(&env, &a, &ada, &["publish"]).await;
        let region = [
            "region", "set", "secret", "--folder", "secret", "--read", "alice",
        ];
        ok(&env, &a, &ada, &region).await;
        // Each user's daemon fetches with their token.
        let alice_node = daemon_of(&env, &alice).await;
        let bob_node = daemon_of(&env, &bob).await;
        ok(
            &env,
            &root,
            &alice,
            &["clone", &server.url(), "alice", "--ref", "main"],
        )
        .await;
        ok(
            &env,
            &root,
            &bob,
            &["clone", &server.url(), "bob", "--ref", "main"],
        )
        .await;
        let (at_alice, at_bob) = (root.join("alice"), root.join("bob"));
        let (of_alice, of_bob) = blocking(move || {
            let key = fs::read(at_alice.join("secret").join("key.txt")).unwrap();
            let shown: Vec<String> = fs::read_dir(&at_bob)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            let looked = fs::symlink_metadata(at_bob.join("secret")).map(|_| ());
            (key, (shown, looked.map_err(|error| error.kind())))
        })
        .await;
        assert_eq!(of_alice, b"the key\n");
        let (mut shown, looked) = of_bob;
        shown.sort();
        assert_eq!(shown, [".urd", "src"]);
        assert_eq!(looked, Err(io::ErrorKind::NotFound));
        // Nothing of it is said removed.
        let status = doc(&ok(&env, &root.join("bob"), &bob, &["status", "--json"]).await);
        assert_eq!(status["changes"], Value::Array(Vec::new()), "{status}");
        ok(&env, &root, &alice, &["unmount", "alice"]).await;
        ok(&env, &root, &bob, &["unmount", "bob"]).await;
        alice_node.stop().await;
        bob_node.stop().await;
    });
}

/// `urd node` as a process of its own, its folder, home and configuration the test's, killed
/// when dropped.
pub(crate) struct Process(pub(crate) Child);

impl Process {
    /// Starts `urd node` on the folder `dir`, in the home `home`, and waits until it serves.
    pub(crate) async fn start(env: &RealEnv, dir: &Path, home: &Path) -> Self {
        Self::start_with(env, dir, home, None).await
    }

    /// Starts `urd node` as [`start`](Self::start) does, with `token` in `URD_TOKEN` if
    /// given: in its environment, never on its command line.
    pub(crate) async fn start_with(
        env: &RealEnv,
        dir: &Path,
        home: &Path,
        token: Option<&Token>,
    ) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_urd"));
        command
            .arg("node")
            .env("URD_NODE_DIR", dir)
            .env("HOME", home)
            .env("URD_CONFIG", home.join("config.toml"))
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env_remove("URD_NODE")
            .env_remove("URD_TOKEN");
        if let Some(token) = token {
            command.env("URD_TOKEN", token.as_str());
        }
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut process = Self(child);
        for _ in 0..30_000 {
            if let Some(found) = urd_node::find(env, dir).await.unwrap()
                && env.net().connect("127.0.0.1", found.port).await.is_ok()
            {
                return process;
            }
            if let Some(status) = process.0.try_wait().unwrap() {
                panic!("urd node ended: {status}");
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("urd node never served {}", dir.display());
    }

    /// Kills the daemon at once, as a crash does, and waits for its end.
    pub(crate) fn kill(&mut self) {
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

#[test]
fn a_crash_of_the_daemon_leaves_a_dead_mount_that_its_next_start_mounts_again_with_its_changes() {
    on_mounts("crash", |env, root, server| async move {
        let home = root.join("home");
        let vars = person(&home, false);
        published(&env, &root.join("a"), &vars, &server, 12).await;
        let node = root.join("node");
        let mut daemon = Process::start(&env, &node, &home).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        ok(
            &env,
            &root,
            &vars,
            &["clone", &server.url(), "v", "--ref", "main"],
        )
        .await;
        let top = root.join("v");
        let at = top.clone();
        blocking(move || fs::write(at.join("dir1").join("file1.txt"), b"changed\n").unwrap()).await;
        // The daemon makes its changes durable every few seconds, and at once for a status.
        let before = doc(&ok(&env, &top, &vars, &["status", "--json"]).await);
        assert_eq!(before["changes"].as_array().unwrap().len(), 1, "{before}");

        daemon.kill();
        let at = top.clone();
        // What the kernel keeps of the names it looked up still answers: a new one can't.
        let dead =
            blocking(move || fs::symlink_metadata(at.join("never-looked-up")).map(|_| ())).await;
        assert_eq!(dead.unwrap_err().raw_os_error(), Some(107), "ENOTCONN");
        assert!(is_mounted(&top));

        let daemon = Process::start(&env, &node, &home).await;
        // It mounts again in the background, the folder empty for a moment between the
        // unmount of the dead mount and the new one: the list of its mounts waits for it.
        let listing = doc(&ok(&env, &root, &vars, &["node", "status", "--json"]).await);
        let mounts = listing["mounts"].as_array().unwrap();
        assert_eq!(mounts.len(), 1, "{listing}");
        assert_eq!(mounts[0]["mounted"], true, "{listing}");
        // No privileged helper here: fusermount3 mounts, and the daemon serves the reads.
        assert_eq!(mounts[0]["mounted_by"], "fusermount3", "{listing}");
        assert_eq!(mounts[0]["passthrough"], false, "{listing}");
        let after = doc(&ok(&env, &top, &vars, &["status", "--json"]).await);
        assert_eq!(changes(&after), changes(&before), "{after}");
        let at = top.clone();
        let read = blocking(move || fs::read(at.join("dir1").join("file1.txt")).unwrap()).await;
        assert_eq!(read, b"changed\n");
        assert!(is_mounted(&top));

        ok(&env, &root, &vars, &["unmount", "v", "--discard"]).await;
        assert!(!is_mounted(&top));
        drop(daemon);
    });
}

#[test]
fn a_virtual_working_copy_that_is_not_mounted_refuses_and_leaves_the_working_copy_around_it() {
    on_mounts("unmounted", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 12).await;
        let node = root.join("node");
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let url = server.url();
        // A materialized working copy of the test's own around the virtual one: a command
        // that looks above the virtual one finds it, and goes no higher.
        let outer = root.join("outer");
        ok(
            &env,
            &root,
            &vars,
            &["clone", &url, "outer", "--materialized"],
        )
        .await;
        let daemon = mounting(&env, &node, &vars).await;
        ok(&env, &outer, &vars, &["clone", &url, "v"]).await;
        let v = outer.join("v");
        assert!(is_mounted(&v));
        let id = workspace_of(&v).await;
        // The mount shows its own `.urd`, and nothing of what is under it.
        assert_eq!(names_in(&v.join(".urd")).await, ["mount"]);
        // The working copy around it holds a change, and sees the virtual one as a
        // repository of its own.
        write(&env, &outer.join("dir1").join("file1.txt"), b"outer's\n").await;
        let around = doc(&ok(&env, &outer, &vars, &["status", "--json"]).await);
        assert_eq!(around["problems"][0]["path"], "v", "{around}");

        // Its daemon stopped, the folder is not mounted: each command there refuses, and
        // says how to bring it back.
        daemon.stop().await;
        assert!(!is_mounted(&v));
        let before = snapshot(&env, &outer).await;
        let lines: [&[&str]; 5] = [
            &["status", "--json"],
            &["diff", "--json"],
            &["log", "--json"],
            &["commit", "-m", "not here", "--json"],
            &["init", "--json"],
        ];
        for line in lines {
            let ran = urd(&env, &v, &vars, line).await;
            let failure = failed(&ran, "not-mounted", Exit::Error);
            let details = &failure["details"];
            assert_eq!(details["top"], v.display().to_string(), "{failure}");
            assert_eq!(details["dir"], node.display().to_string(), "{failure}");
            assert_eq!(details["error"], Value::Null, "{failure}");
        }
        let ran = urd(&env, &v, &vars, &["status"]).await;
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        assert!(ran.err.contains("`urd node`"), "{ran:?}");
        // The working copy around it is as it was, its repository too, and sees the same.
        assert_eq!(snapshot(&env, &outer).await, before);
        let unmounted = doc(&ok(&env, &outer, &vars, &["status", "--json"]).await);
        assert_eq!(unmounted, around);
        // What refused is a marker under the mount, which names the working copy.
        let marker = doc(&fs::read_to_string(v.join(".urd").join("unmounted")).unwrap());
        assert_eq!(marker["schema"], "urd.unmounted.v1", "{marker}");
        assert_eq!(marker["workspace"], id.as_str(), "{marker}");
        assert_eq!(marker["node"], node.display().to_string(), "{marker}");

        // Once its daemon mounted it again, they work.
        let daemon = mounting(&env, &node, &vars).await;
        up(&env, &node, &v).await;
        assert_eq!(names_in(&v.join(".urd")).await, ["mount"]);
        let status = doc(&ok(&env, &v, &vars, &["status", "--json"]).await);
        assert_eq!(status["changes"], Value::Array(Vec::new()), "{status}");
        let at = v.join("dir2").join("file2.txt");
        blocking(move || fs::write(at, b"v's\n").unwrap()).await;
        let diff = doc(&ok(&env, &v, &vars, &["diff", "--json"]).await);
        assert_eq!(diff["changes"].as_array().unwrap().len(), 1, "{diff}");
        let made = doc(&ok(&env, &v, &vars, &["commit", "-m", "in v", "--json"]).await);
        assert_eq!(made["schema"], "urd.commit.v1", "{made}");
        let around = doc(&ok(&env, &outer, &vars, &["status", "--json"]).await);
        assert_eq!(around["changes"].as_array().unwrap().len(), 1, "{around}");
        assert_eq!(around["changes"][0]["path"], "dir1/file1.txt", "{around}");

        // One its daemon keeps and could not mount: the failure says why, and `urd unmount`
        // in it, which can't read its changes, ends it with `--discard` only.
        daemon.stop().await;
        let record = node.join("workspaces").join(&id).join("record.json");
        let mut kept: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        kept["root_tree"] = Value::from("no id");
        fs::write(&record, serde_json::to_vec_pretty(&kept).unwrap()).unwrap();
        let daemon = mounting(&env, &node, &vars).await;
        let said = kept_at(&env, &node, &v).await;
        assert!(!said.mounted, "{said:?}");
        assert!(!is_mounted(&v));
        let ran = urd(&env, &v, &vars, &["status", "--json"]).await;
        let failure = failed(&ran, "not-mounted", Exit::Error);
        let error = failure["details"]["error"].as_str().unwrap();
        assert!(error.contains("root tree"), "{failure}");
        let ran = urd(&env, &v, &vars, &["unmount", "--json"]).await;
        failed(&ran, "not-mounted", Exit::Error);
        let unmounted = doc(&ok(&env, &v, &vars, &["unmount", "--discard", "--json"]).await);
        assert_eq!(unmounted["workspace"], id.as_str(), "{unmounted}");
        // Forgotten, it leaves the folder empty, as an unmount does.
        assert_eq!(names_in(&v).await, Vec::<String>::new());
        daemon.stop().await;
    });
}

#[test]
fn a_command_as_the_daemon_starts_waits_until_it_mounted_the_working_copy_again() {
    on_mounts("remount", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 3).await;
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        ok(&env, &root, &vars, &["clone", &server.url(), "v"]).await;
        let v = root.join("v");
        let at = v.clone();
        blocking(move || fs::write(at.join("dir1").join("file1.txt"), b"changed\n").unwrap()).await;
        let before = doc(&ok(&env, &v, &vars, &["status", "--json"]).await);
        assert_eq!(before["changes"].as_array().unwrap().len(), 1, "{before}");
        daemon.stop().await;
        assert!(!is_mounted(&v));

        // A daemon that mounts what it keeps only once a call waits for it: the command
        // finds the folder not mounted, its marker there, asks the daemon, which mounts it
        // meanwhile, and reads the mount's own file once it answers.
        let options = mount_options(&vars).with_mounts_after_a_call(true);
        let daemon = Daemon::start_with(&env, &node, options).await;
        assert!(!is_mounted(&v), "mounted before a call waited for it");
        let after = doc(&ok(&env, &v, &vars, &["status", "--json"]).await);
        assert_eq!(changes(&after), changes(&before), "{after}");
        assert!(is_mounted(&v));

        ok(&env, &root, &vars, &["unmount", "v", "--discard"]).await;
        assert!(!is_mounted(&v));
        daemon.stop().await;
    });
}

#[test]
fn an_unmount_leaves_the_folder_empty_and_a_marker_no_daemon_keeps_is_cleared() {
    on_mounts("forgotten", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 3).await;
        let node = root.join("node");
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let url = server.url();
        let outer = root.join("outer");
        ok(
            &env,
            &root,
            &vars,
            &["clone", &url, "outer", "--materialized"],
        )
        .await;
        let daemon = mounting(&env, &node, &vars).await;
        for dir in ["v", "w"] {
            ok(&env, &outer, &vars, &["clone", &url, dir]).await;
        }
        let (v, w) = (outer.join("v"), outer.join("w"));
        // An unmount without changes takes the marker with the working copy.
        ok(&env, &outer, &vars, &["unmount", "v"]).await;
        assert!(!is_mounted(&v));
        assert_eq!(names_in(&v).await, Vec::<String>::new());

        // A daemon whose folder was emptied keeps no working copy: the marker left under
        // the mount refuses, says so, and `urd unmount` clears it.
        daemon.stop().await;
        fs::remove_dir_all(node.join("workspaces")).unwrap();
        let daemon = mounting(&env, &node, &vars).await;
        let ran = urd(&env, &w, &vars, &["status", "--json"]).await;
        let failure = failed(&ran, "not-mounted", Exit::Error);
        assert!(failure["details"]["error"].is_string(), "{failure}");
        let unmounted = doc(&ok(&env, &outer, &vars, &["unmount", "w", "--json"]).await);
        assert_eq!(unmounted["schema"], "urd.unmount.v1", "{unmounted}");
        assert_eq!(names_in(&w).await, Vec::<String>::new());
        daemon.stop().await;
    });
}

/// The number Linux gives an error of the disk, `EIO`: what a read through a mount answers
/// when the daemon could not fetch the file.
const EIO: i32 = 5;

/// Longer than the daemon keeps what it read of its user's file of tokens.
const TOKENS_SEEN: Duration =
    urd_node::workspace::TOKENS_READ_EVERY.saturating_add(Duration::from_millis(200));

/// Reads the file at `path` through the kernel: its bytes, or the number of the system's
/// error.
async fn read_through(path: PathBuf) -> Result<Vec<u8>, Option<i32>> {
    blocking(move || fs::read(path).map_err(|error| error.raw_os_error())).await
}

/// Keeps `token` for the server of `url` with `urd login`, in the home of `vars`.
async fn login(env: &RealEnv, cwd: &Path, vars: &Vars, url: &str, token: &Token) {
    let ran = urd_in(
        env,
        cwd,
        vars,
        &["login", url, "--token"],
        token.as_str().as_bytes(),
    )
    .await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
}

/// The record that the daemon of the folder `node` keeps of the working copy `id`.
fn record_of(node: &Path, id: &str) -> PathBuf {
    node.join("workspaces").join(id).join("record.json")
}

/// Whether the record of the working copy `id` of the daemon of `node` keeps a token: its
/// value is never shown.
fn keeps_token(node: &Path, id: &str) -> bool {
    let record: Value = serde_json::from_slice(&fs::read(record_of(node, id)).unwrap()).unwrap();
    record.get("token").is_some_and(|token| !token.is_null())
}

#[test]
fn a_virtual_working_copy_fetches_with_the_token_its_user_keeps_now() {
    on_mounts("tokens", |env, root, server| async move {
        let home = root.join("home");
        let vars = person(&home, false);
        published(&env, &root.join("a"), &vars, &server, 12).await;
        let node = root.join("node");
        let mut daemon = Process::start(&env, &node, &home).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let url = server.url();
        ok(&env, &root, &vars, &["clone", &url, "v", "--ref", "main"]).await;
        let top = root.join("v");
        let id = workspace_of(&top).await;
        let file = |n: usize| top.join(format!("dir{n}")).join(format!("file{n}.txt"));
        // The daemon keeps no token of its own: it reads its user's, as `urd login` keeps it.
        assert!(
            !keeps_token(&node, &id),
            "the record of the working copy keeps a token"
        );
        assert!(read_through(file(0)).await.is_ok());

        // Logged out, the user's daemon is too: its next fetch is refused.
        ok(&env, &root, &vars, &["logout", &url]).await;
        tokio::time::sleep(TOKENS_SEEN).await;
        assert_eq!(read_through(file(1)).await, Err(Some(EIO)));

        // A token of another server is refused as well; a good one is taken at once, without
        // a restart.
        let other = root.join("other");
        data_folder(&env, &other).await;
        let foreign = token_of(&env, &other, "ada", Op::Read).await;
        login(&env, &root, &vars, &url, &foreign).await;
        tokio::time::sleep(TOKENS_SEEN).await;
        assert_eq!(read_through(file(2)).await, Err(Some(EIO)));
        login(&env, &root, &vars, &url, &server.read).await;
        tokio::time::sleep(TOKENS_SEEN).await;
        assert!(
            read_through(file(1))
                .await
                .unwrap()
                .starts_with(b"the file 1\n")
        );
        assert!(
            read_through(file(2))
                .await
                .unwrap()
                .starts_with(b"the file 2\n")
        );

        // A daemon started with URD_TOKEN sends that one, whatever the file keeps.
        ok(&env, &root, &vars, &["logout", &url]).await;
        daemon.kill();
        let daemon = Process::start_with(&env, &node, &home, Some(&server.read)).await;
        up(&env, &node, &top).await;
        assert!(
            read_through(file(3))
                .await
                .unwrap()
                .starts_with(b"the file 3\n")
        );
        ok(&env, &root, &vars, &["unmount", "v"]).await;
        assert!(!is_mounted(&top));
        drop(daemon);
    });
}

#[test]
fn a_token_an_older_daemon_kept_in_a_record_serves_until_the_user_s_own_is_seen() {
    on_mounts("old-token", |env, root, server| async move {
        let home = root.join("home");
        let vars = person(&home, false);
        published(&env, &root.join("a"), &vars, &server, 12).await;
        let node = root.join("node");
        let mut daemon = Process::start(&env, &node, &home).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let url = server.url();
        ok(&env, &root, &vars, &["clone", &url, "v", "--ref", "main"]).await;
        let top = root.join("v");
        let id = workspace_of(&top).await;
        let file = |n: usize| top.join(format!("dir{n}")).join(format!("file{n}.txt"));
        daemon.kill();
        // The record holds the token, as an older daemon kept it, and the user's file none.
        let path = record_of(&node, &id);
        let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        record["token"] = Value::from(server.write.as_str());
        fs::write(&path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
        ok(&env, &root, &vars, &["logout", &url]).await;

        // The daemon fetches with it, and commits with it; the record, written again, keeps
        // it no more.
        let daemon = Process::start(&env, &node, &home).await;
        up(&env, &node, &top).await;
        assert!(
            read_through(file(0))
                .await
                .unwrap()
                .starts_with(b"the file 0\n")
        );
        let at = file(0);
        blocking(move || fs::write(at, b"changed\n").unwrap()).await;
        ok(&env, &top, &vars, &["commit", "-m", "with the old token"]).await;
        assert!(
            !keeps_token(&node, &id),
            "the record of the working copy keeps a token"
        );
        assert!(
            read_through(file(1))
                .await
                .unwrap()
                .starts_with(b"the file 1\n")
        );

        // Once the user keeps one, the daemon takes theirs, and forgets the record's: a
        // logout then ends its access.
        login(&env, &root, &vars, &url, &server.read).await;
        tokio::time::sleep(TOKENS_SEEN).await;
        assert!(
            read_through(file(2))
                .await
                .unwrap()
                .starts_with(b"the file 2\n")
        );
        ok(&env, &root, &vars, &["logout", &url]).await;
        tokio::time::sleep(TOKENS_SEEN).await;
        assert_eq!(read_through(file(3)).await, Err(Some(EIO)));
        ok(&env, &root, &vars, &["unmount", "v"]).await;
        assert!(!is_mounted(&top));
        drop(daemon);
    });
}

/// The files of the measured repository, and its folders.
pub(crate) const SPEED_FILES: usize = 80_000;
pub(crate) const SPEED_FOLDERS: usize = 5_000;

/// The files changed for the measured status.
pub(crate) const SPEED_CHANGED: usize = 100;

/// The median of `times`, and its tenth and ninetieth hundredths.
pub(crate) fn spread(mut times: Vec<Duration>) -> (Duration, Duration, Duration) {
    times.sort_unstable();
    let at = |part: usize| times[(times.len() - 1) * part / 100];
    (at(50), at(10), at(90))
}

/// The time of `work`, boxed: the futures of commands are large.
pub(crate) fn timed<'a, T: 'a>(
    work: impl Future<Output = T> + 'a,
) -> std::pin::Pin<Box<dyn Future<Output = (T, Duration)> + 'a>> {
    Box::pin(async move {
        let start = std::time::Instant::now();
        let value = work.await;
        (value, start.elapsed())
    })
}

/// Generates the measured tree in `a`, commits it, and publishes it to `server`.
pub(crate) async fn speed_tree(env: &RealEnv, a: &Path, vars: &Vars, server: &Running) {
    mkdir(env, a).await;
    ok(env, a, vars, &["init"]).await;
    let at = a.to_path_buf();
    blocking(move || {
        for n in 0..SPEED_FILES {
            let dir = at
                .join(format!("g{:02}", n % 50))
                .join(format!("s{:04}", n % SPEED_FOLDERS));
            if n < SPEED_FOLDERS {
                fs::create_dir_all(&dir).unwrap();
            }
            let text = format!("file {n}\n").repeat(4 + n % 32);
            fs::write(dir.join(format!("f{n:05}.txt")), text).unwrap();
        }
    })
    .await;
    let (_, made) = timed(ok(env, a, vars, &["commit", "-m", "the files"])).await;
    ok(env, a, vars, &["remote", "add", "origin", &server.url()]).await;
    let token = server.write.as_str().as_bytes();
    let ran = urd_in(env, a, vars, &["login", "origin", "--token"], token).await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    let (_, sent) = timed(ok(env, a, vars, &["publish"])).await;
    println!("the tree: {SPEED_FILES} files, committed in {made:?}, published in {sent:?}");
}

/// Times a virtual clone and a materialized one into `root` through the daemon of `vars`,
/// each the first time and then three times; and gives the virtual one at `v1` and the
/// materialized one at `full1`.
async fn speed_clones(env: &RealEnv, root: &Path, vars: &Vars, url: &str) {
    let clone = |dir: String, materialized: bool| {
        let mut line = vec![
            "clone".to_owned(),
            url.to_owned(),
            dir,
            "--ref".to_owned(),
            "main".to_owned(),
        ];
        if materialized {
            line.push("--materialized".to_owned());
        }
        timed(async move {
            let line: Vec<&str> = line.iter().map(String::as_str).collect();
            ok(env, root, vars, &line).await
        })
    };
    let (_, first_virtual) = clone("v0".to_owned(), false).await;
    let (_, first_materialized) = clone("full0".to_owned(), true).await;
    let (mut virtual_clones, mut materialized_clones) = (Vec::new(), Vec::new());
    for run in 1..=3 {
        virtual_clones.push(clone(format!("v{run}"), false).await.1);
        materialized_clones.push(clone(format!("full{run}"), true).await.1);
    }
    let (v, m) = (spread(virtual_clones), spread(materialized_clones));
    println!(
        "clone: virtual {:?} (the first {first_virtual:?}), materialized {:?} (the first \
         {first_materialized:?}); medians of 3",
        v.0, m.0
    );
}

/// Changes the same files in each of `tops`, then times a status in each.
async fn speed_status(env: &RealEnv, vars: &Vars, tops: [(&str, PathBuf); 2]) {
    for (_, top) in &tops {
        let top = top.clone();
        blocking(move || {
            for n in 0..SPEED_CHANGED {
                let n = n * (SPEED_FILES / SPEED_CHANGED);
                let path = top
                    .join(format!("g{:02}", n % 50))
                    .join(format!("s{:04}", n % SPEED_FOLDERS))
                    .join(format!("f{n:05}.txt"));
                fs::write(path, format!("changed {n}\n")).unwrap();
            }
        })
        .await;
    }
    for (what, top) in tops {
        let mut times = Vec::new();
        for _ in 0..30 {
            let (out, time) = timed(ok(env, &top, vars, &["status", "--json"])).await;
            assert_eq!(
                doc(&out)["changes"].as_array().unwrap().len(),
                SPEED_CHANGED
            );
            times.push(time);
        }
        let (p50, p10, p90) = spread(times);
        println!(
            "status with {SPEED_CHANGED} changes, {what}: {p50:?} (p10 {p10:?}, p90 {p90:?}; 30 \
             runs)"
        );
    }
}

/// The time of a virtual clone, of a status in it with changes, and of a long listing of
/// it, against a materialized clone, of a generated tree of 80,000 files in 5,000 folders
/// published to a server on the loopback, through a warm daemon. Printed, not asserted, as a
/// shared machine gives times that vary; but a listing that fetched a content fails. Run it
/// in a release build:
///
/// ```sh
/// cargo test --release -p urd-cli --test it remote::mounts::mount_speed -- --ignored --nocapture
/// ```
#[test]
#[ignore = "a measurement: run it in a release build, with --nocapture"]
fn mount_speed_of_a_clone_a_status_and_a_long_listing() {
    on_mounts("speed", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        speed_tree(&env, &root.join("a"), &vars, &server).await;
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        // Warm: the daemon holds the tree once the first clone of each kind read it.
        speed_clones(&env, &root, &vars, &server.url()).await;

        // A long listing: every entry's kind, size and mode, no content.
        let id = workspace_of(&root.join("v1")).await;
        let stats = daemon.view.workspace_stats(&id).await.unwrap();
        let (v1, full1) = (root.join("v1"), root.join("full1"));
        for (what, top) in [("virtual", v1.clone()), ("materialized", full1.clone())] {
            let (cold, warm) = blocking(move || {
                let start = std::time::Instant::now();
                let count = listed(&top).len();
                let cold = start.elapsed();
                let start = std::time::Instant::now();
                assert_eq!(listed(&top).len(), count);
                (cold, start.elapsed())
            })
            .await;
            println!("ls -lR, {what}: first {cold:?}, again {warm:?}");
        }
        let contents = stats.contents.load(Ordering::Relaxed);
        println!("contents asked by the listing of the virtual clone: {contents}");
        assert_eq!(contents, 0);

        // A status with 100 changed files.
        speed_status(&env, &vars, [("virtual", v1), ("materialized", full1)]).await;
        for run in 0..=3 {
            let top = format!("v{run}");
            ok(&env, &root, &vars, &["unmount", &top, "--discard"]).await;
        }
        daemon.stop().await;
    });
}
