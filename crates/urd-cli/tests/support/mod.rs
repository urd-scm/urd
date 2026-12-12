//! What the tests share: running a command line in process, on the simulated disk or on a
//! real one, and laying out files on either.

#![allow(
    dead_code,
    unreachable_pub,
    reason = "each test file uses a part of the support"
)]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

pub mod counting;
pub mod git;
pub mod history;
pub mod spy;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use urd_cli::repository::Location;
use urd_cli::{Call, Exit, repo};
use urd_engine::{RepoApi, WorkspaceName};
use urd_env::sim::{DiskFaults, SimBuilder, SimEnv};
use urd_env::{EntryKind, Env, File, Fs, OpenOptions, RealEnv};
use urd_types::changeset::Changeset;
use urd_types::id::ChangesetId;

/// What a command did: its exit code and what it wrote on each output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ran {
    pub exit: Exit,
    pub out: String,
    pub err: String,
}

/// The variables of a call, from pairs.
pub fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, OsString> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
        .collect()
}

/// A call of `args` in `cwd`, with `vars`, its outputs not terminals.
pub fn call(args: &[&str], cwd: &Path, vars: BTreeMap<String, OsString>) -> Call {
    Call {
        args: args.iter().map(OsString::from).collect(),
        cwd: cwd.to_path_buf(),
        vars,
        stdout_is_terminal: false,
        stderr_is_terminal: false,
        utc_offset: || Some(0),
        stdin: urd_cli::Stdin::empty(),
    }
}

/// Runs `call` in process, on `env`.
pub async fn run_on<E: Env>(env: E, call: Call) -> Ran {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let exit = urd_cli::run(env, call, &mut out, &mut err).await;
    Ran {
        exit,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

/// Runs the line `args` in process on the simulated disk, in `/`, with no variables.
pub fn run(args: &[&str]) -> Ran {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    in_sim(move |env| async move {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        run_on(env, call(&args, Path::new("/"), BTreeMap::new())).await
    })
}

/// Runs `test` as the one client of a simulation without faults, and returns what it
/// returned. A tick is 100 ms: a test that waits for its files to settle sleeps minutes.
pub fn in_sim<T, F, Fut>(test: F) -> T
where
    T: 'static,
    F: FnOnce(SimEnv) -> Fut,
    Fut: Future<Output = T> + 'static,
{
    let mut sim = SimBuilder::new(7)
        .tick(Duration::from_millis(100))
        .duration(Duration::from_secs(3600))
        .build();
    let out = Rc::new(RefCell::new(None));
    let result = out.clone();
    sim.client("test", move |env| {
        let run = test(env);
        async move {
            *result.borrow_mut() = Some(run.await);
            Ok(())
        }
    })
    .unwrap();
    sim.run().unwrap();
    out.borrow_mut().take().unwrap()
}

/// Runs `test` as [`in_sim`] does, on a disk whose every operation takes 1 ms: so that a
/// command yields to the other tasks between each two of its operations.
pub fn in_slow_sim<T, F, Fut>(test: F) -> T
where
    T: 'static,
    F: FnOnce(SimEnv) -> Fut,
    Fut: Future<Output = T> + 'static,
{
    let mut sim = SimBuilder::new(7)
        .duration(Duration::from_secs(3600))
        .build();
    let out = Rc::new(RefCell::new(None));
    let result = out.clone();
    sim.client("test", move |env| {
        let run = test(env);
        async move {
            *result.borrow_mut() = Some(run.await);
            Ok(())
        }
    })
    .unwrap();
    let ms = Duration::from_millis(1);
    sim.set_disk_faults(
        "test",
        DiskFaults {
            min_latency: ms,
            max_latency: ms,
            min_sync_latency: ms,
            max_sync_latency: ms,
            ..DiskFaults::default()
        },
    )
    .unwrap();
    sim.run().unwrap();
    out.borrow_mut().take().unwrap()
}

/// Runs `test` on the real disk, in a new scratch directory, removed after.
pub fn on_real<T, F, Fut>(test: F) -> T
where
    F: FnOnce(RealEnv, PathBuf) -> Fut,
    Fut: Future<Output = T>,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let env = RealEnv::new();
    let dir = scratch_dir(&env);
    let value = runtime.block_on(test(env.clone(), dir.clone()));
    remove_tree(&env, &dir);
    value
}

/// A new, empty directory under the system's temporary directory, with a short name.
fn scratch_dir(env: &RealEnv) -> PathBuf {
    let mut name = String::from("urd-cli-");
    for byte in &env.random_u64().unwrap().to_le_bytes()[..6] {
        write!(name, "{byte:02x}").unwrap();
    }
    let dir = std::env::temp_dir().join(name);
    env.fs().create_dir_all(&dir).unwrap();
    dir
}

/// Removes `dir` and everything in it.
fn remove_tree(env: &RealEnv, dir: &Path) {
    for entry in env.fs().read_dir(dir).unwrap() {
        let path = dir.join(&entry.name);
        match entry.kind {
            EntryKind::Dir => remove_tree(env, &path),
            // A link is removed, not followed.
            EntryKind::File | EntryKind::Symlink | EntryKind::Other => {
                env.fs().remove_file(&path).unwrap();
            }
        }
    }
    env.fs().remove_dir(dir).unwrap();
}

/// Makes the directory `path` and its parents.
pub async fn mkdir<E: Env>(env: &E, path: &Path) {
    let (fs, path) = (env.fs().clone(), path.to_path_buf());
    env.blocking(move || fs.create_dir_all(&path))
        .await
        .unwrap();
}

/// Writes the file `path`, and makes its parents.
pub async fn write<E: Env>(env: &E, path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        mkdir(env, parent).await;
    }
    let (fs, path, bytes) = (env.fs().clone(), path.to_path_buf(), bytes.to_vec());
    env.blocking(move || {
        let file = fs.open(&path, &OpenOptions::create())?;
        file.set_len(0)?;
        file.write_all_at(&bytes, 0)
    })
    .await
    .unwrap();
}

/// Makes the symbolic link `link` to `target`, and its parents. `false` if the system
/// refused it: Windows does, to accounts without the privilege.
pub async fn symlink<E: Env>(env: &E, target: &Path, link: &Path) -> bool {
    if let Some(parent) = link.parent() {
        mkdir(env, parent).await;
    }
    let (fs, target, link) = (env.fs().clone(), target.to_path_buf(), link.to_path_buf());
    match env.blocking(move || fs.symlink(&target, &link)).await {
        Ok(()) => true,
        Err(error) if cfg!(windows) && error.raw_os_error() == Some(1314) => false,
        Err(error) => panic!("can't make a link: {error}"),
    }
}

/// A writer that fails once it has taken `room` bytes, with an error of `kind`.
pub struct Failing {
    pub room: usize,
    pub kind: io::ErrorKind,
    pub taken: Vec<u8>,
}

impl io::Write for Failing {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let left = self.room - self.taken.len();
        if left == 0 {
            return Err(io::Error::new(self.kind, "the reader went away"));
        }
        let n = left.min(buf.len());
        self.taken.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The text of `path` as a JSON string, quotes included: as a document writes it.
pub fn json(path: &Path) -> String {
    serde_json::to_string(&path.to_string_lossy()).unwrap()
}

/// `relative` under `root`, joined name by name as the code joins paths.
pub fn under(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .filter(|name| !name.is_empty())
        .fold(root.to_path_buf(), |path, name| path.join(name))
}

/// The variables of a person who can record changes.
pub fn identity() -> BTreeMap<String, OsString> {
    vars(&[
        ("URD_USER_NAME", "Ada Lovelace"),
        ("URD_USER_EMAIL", "ada@example.com"),
    ])
}

/// What is under `dir`, at any depth: each directory, link and file by its path from `dir`,
/// with what a file holds or where a link leads.
pub async fn snapshot<E: Env>(env: &E, dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let (fs, dir) = (env.fs().clone(), dir.to_path_buf());
    env.blocking(move || {
        let mut found = BTreeMap::new();
        let mut todo = vec![PathBuf::new()];
        while let Some(relative) = todo.pop() {
            for entry in fs.read_dir(&dir.join(&relative)).unwrap() {
                let path = relative.join(&entry.name);
                let full = dir.join(&path);
                let held = match entry.kind {
                    EntryKind::Dir => {
                        todo.push(path.clone());
                        b"dir".to_vec()
                    }
                    EntryKind::Symlink => {
                        let target = fs.read_link(&full).unwrap();
                        target.to_string_lossy().as_bytes().to_vec()
                    }
                    EntryKind::File => {
                        let file = fs.open(&full, &OpenOptions::read_only()).unwrap();
                        let mut bytes = vec![0; usize::try_from(file.len().unwrap()).unwrap()];
                        file.read_exact_at(&mut bytes, 0).unwrap();
                        bytes
                    }
                    EntryKind::Other => b"other".to_vec(),
                };
                found.insert(path, held);
            }
        }
        found
    })
    .await
}

/// No variables.
pub fn no_vars() -> BTreeMap<String, OsString> {
    BTreeMap::new()
}

/// Makes a repository whose working copy is `w`, made first.
pub async fn init<E: Env>(env: &E, w: &Path) {
    mkdir(env, w).await;
    let ran = urd(env, w, &no_vars(), &["init"]).await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
}

/// Sets or clears the executable bit of `path`.
pub async fn executable<E: Env>(env: &E, path: &Path, on: bool) {
    let (fs, path) = (env.fs().clone(), path.to_path_buf());
    env.blocking(move || fs.set_executable(&path, on))
        .await
        .unwrap();
}

/// Removes the file, the link or the empty directory `path`.
pub async fn remove<E: Env>(env: &E, path: &Path) {
    let (fs, path) = (env.fs().clone(), path.to_path_buf());
    env.blocking(move || match fs.metadata(&path)?.kind {
        EntryKind::Dir => fs.remove_dir(&path),
        _ => fs.remove_file(&path),
    })
    .await
    .unwrap();
}

/// A person's line of a change: its letter, two spaces, the path built name by name.
pub fn line(letter: char, names: &[&str]) -> String {
    let path = names
        .iter()
        .fold(PathBuf::new(), |path, name| path.join(name));
    format!("{letter}  {}\n", path.display())
}

/// The head of the workspace of the repository whose working copy is `top`.
pub async fn head<E: Env>(env: &E, top: &Path) -> Option<ChangesetId> {
    let opened = repo::open(env, &Location::of_top(top.to_path_buf()))
        .await
        .unwrap();
    let workspace = opened
        .engine
        .workspace(&WorkspaceName::default_workspace())
        .await
        .unwrap();
    opened.local.close().await.unwrap();
    workspace.and_then(|workspace| workspace.head)
}

/// The changeset `id` of the repository whose working copy is `top`.
pub async fn changeset<E: Env>(env: &E, top: &Path, id: ChangesetId) -> Changeset {
    let opened = repo::open(env, &Location::of_top(top.to_path_buf()))
        .await
        .unwrap();
    let found = opened.engine.changesets(&[id]).await.unwrap();
    opened.local.close().await.unwrap();
    found.into_iter().next().unwrap().unwrap()
}

/// Runs the line `args` in `cwd`, with `vars`, on `env`.
pub async fn urd<E: Env>(
    env: &E,
    cwd: &Path,
    vars: &BTreeMap<String, OsString>,
    args: &[&str],
) -> Ran {
    run_on(env.clone(), call(args, cwd, vars.clone())).await
}

/// Runs the line `args` in `cwd`, with `vars`, on `env`: its exit code, the bytes of its
/// standard output, which need not be text, and its standard error.
pub async fn urd_raw<E: Env>(
    env: &E,
    cwd: &Path,
    vars: &BTreeMap<String, OsString>,
    args: &[&str],
) -> (Exit, Vec<u8>, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let exit = urd_cli::run(
        env.clone(),
        call(args, cwd, vars.clone()),
        &mut out,
        &mut err,
    )
    .await;
    (exit, out, String::from_utf8(err).unwrap())
}

/// A path for a person: `names` joined with the system's separator.
pub fn shown(names: &[&str]) -> String {
    names
        .iter()
        .fold(PathBuf::new(), |path, name| path.join(name))
        .display()
        .to_string()
}

/// What a command that answers `out` gives, with nothing on standard error.
pub fn answered(out: &str) -> Ran {
    Ran {
        exit: Exit::Ok,
        out: out.to_owned(),
        err: String::new(),
    }
}

/// What a command that fails with `exit` gives, with `--json`: the document `json` and the
/// text `err`.
pub fn failed_json(exit: Exit, json: &str, err: &str) -> Ran {
    Ran {
        exit,
        out: format!("{json}\n"),
        err: err.to_owned(),
    }
}
