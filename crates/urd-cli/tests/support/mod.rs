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

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use urd_cli::{Call, Exit};
use urd_env::sim::{SimBuilder, SimEnv};
use urd_env::{EntryKind, Env, File, Fs, OpenOptions, RealEnv};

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

/// A call of `args` in `cwd`, with `vars`, its output not a terminal.
pub fn call(args: &[&str], cwd: &Path, vars: BTreeMap<String, OsString>) -> Call {
    Call {
        args: args.iter().map(OsString::from).collect(),
        cwd: cwd.to_path_buf(),
        vars,
        stdout_is_terminal: false,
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
/// returned.
pub fn in_sim<T, F, Fut>(test: F) -> T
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
