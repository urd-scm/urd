//! What the tests of remote repositories share: a person's variables, calls with a standard
//! input, the files of a working copy, and the two ways to run a server and its clients.

#![allow(dead_code, reason = "each test uses a part of the helpers")]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use urd_cli::{Exit, Stdin};
use urd_env::sim::{SimBuilder, SimEnv};
use urd_env::{EntryKind, Env, Fs, RealEnv};

use crate::server::{HOST, Minted, Running, sim_server};
use crate::support::{Ran, call, run_on, snapshot};

/// The variables of a person on a machine whose configuration folder is `home`: who they
/// are, and where their files of configuration and their tokens are. `plain` lets plain
/// http reach a host off the loopback, as the hosts of a simulation are.
pub(crate) fn person(home: &Path, plain: bool) -> BTreeMap<String, OsString> {
    let mut vars = BTreeMap::from([
        ("URD_USER_NAME".to_owned(), OsString::from("Ada Lovelace")),
        (
            "URD_USER_EMAIL".to_owned(),
            OsString::from("ada@example.com"),
        ),
        (
            "URD_CONFIG".to_owned(),
            home.join("config.toml").into_os_string(),
        ),
    ]);
    if plain {
        vars.insert("URD_INSECURE_PLAIN".to_owned(), OsString::from("1"));
    }
    vars
}

/// Runs the line `args` in `cwd`, with `vars`, on `env`.
pub(crate) async fn urd<E: Env>(
    env: &E,
    cwd: &Path,
    vars: &BTreeMap<String, OsString>,
    args: &[&str],
) -> Ran {
    run_on(env.clone(), call(args, cwd, vars.clone())).await
}

/// Runs the line `args` as [`urd`] does, with `input` on its standard input.
pub(crate) async fn urd_in<E: Env>(
    env: &E,
    cwd: &Path,
    vars: &BTreeMap<String, OsString>,
    args: &[&str],
    input: &[u8],
) -> Ran {
    let mut call = call(args, cwd, vars.clone());
    call.stdin = Stdin::bytes(input.to_vec());
    run_on(env.clone(), call).await
}

/// Runs the line `args` as [`urd`] does, and checks that it succeeded.
pub(crate) async fn ok<E: Env>(
    env: &E,
    cwd: &Path,
    vars: &BTreeMap<String, OsString>,
    args: &[&str],
) -> String {
    let ran = urd(env, cwd, vars, args).await;
    assert_eq!(
        ran.exit,
        Exit::Ok,
        "urd {args:?} in {}: {ran:?}",
        cwd.display()
    );
    ran.out
}

/// The files of the working copy `top`, without the repository's own directory.
pub(crate) async fn files<E: Env>(env: &E, top: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    snapshot(env, top)
        .await
        .into_iter()
        .filter(|(path, _)| !path.starts_with(".urd"))
        .collect()
}

/// Runs `test` on a runtime of several threads with the real disk and network, in a new
/// scratch directory under the system's temporary directory, removed after; with a server
/// of the repository `mono` on the loopback, its data folder in the scratch directory.
pub(crate) fn on_loopback<T, F, Fut>(test: F) -> T
where
    F: FnOnce(RealEnv, PathBuf, Running) -> Fut,
    Fut: Future<Output = T>,
{
    // Made before the runtime, so that it is dropped after it, as a failed test unwinds too.
    let env = RealEnv::new();
    let scratch = Scratch(scratch_dir(&env));
    let dir = scratch.0.clone();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let value = runtime.block_on(async {
        let server = Running::start(&dir.join("data")).await;
        test(env.clone(), dir.join("w"), server).await
    });
    drop(runtime);
    drop(scratch);
    value
}

/// A scratch directory, removed when dropped: after the test, or as a failed test unwinds.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        remove_tree(&RealEnv::new(), &self.0);
    }
}

/// Runs `test` as the client `test` of a simulation of `seed`, beside the host
/// [`HOST`](crate::server::HOST) that serves the repository `mono`, and returns what it
/// returned. The test is given the tokens the server minted.
pub(crate) fn on_turmoil<T, F, Fut>(seed: u64, test: F) -> T
where
    T: 'static,
    F: FnOnce(SimEnv, Minted) -> Fut,
    Fut: Future<Output = T> + 'static,
{
    let mut sim = SimBuilder::new(seed)
        .tick(Duration::from_millis(1))
        .duration(Duration::from_secs(7200))
        .build();
    let minted = Minted::default();
    let host = minted.clone();
    sim.host(HOST, move |env| sim_server(env, host.clone()))
        .unwrap();
    let out = Rc::new(RefCell::new(None));
    let result = out.clone();
    sim.client("test", move |env| {
        let run = test(env, minted);
        async move {
            *result.borrow_mut() = Some(run.await);
            Ok(())
        }
    })
    .unwrap();
    sim.run().unwrap();
    out.borrow_mut().take().unwrap()
}

/// A new, empty directory under the system's temporary directory, with a short name.
fn scratch_dir(env: &RealEnv) -> PathBuf {
    let mut name = String::from("urd-remote-");
    for byte in &env.random_u64().unwrap().to_le_bytes()[..6] {
        write!(name, "{byte:02x}").unwrap();
    }
    let dir = std::env::temp_dir().join(name);
    env.fs().create_dir_all(&dir).unwrap();
    dir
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
