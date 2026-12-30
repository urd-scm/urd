//! What the tests share: a working copy to edit through any `Env`, states and changes to
//! expect, a simulated machine, and the comparison that reads every file.

#![allow(dead_code, reason = "each test crate uses a part of the support")]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

pub(crate) mod oracle;
pub(crate) mod trial;

use std::cell::{Cell, RefCell};
use std::fmt::Write as _;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use urd_env::sim::{DiskFaults, Sim, SimBuilder, SimEnv};
use urd_env::{EntryKind, Env, File, Fs, OpenOptions, RealEnv};
use urd_types::changeset::FileKind;
use urd_types::path::RepoPath;
use urd_wc::{Change, FileState, Filter, MemBase, Options, StatCache, Status, StatusError};

/// The epoch of every simulation here: a whole second, so that rounding is easy to see.
pub(crate) fn epoch() -> SystemTime {
    // 2026-01-01 00:00:00 UTC, the default.
    SystemTime::UNIX_EPOCH + Duration::from_hours(490_896)
}

pub(crate) fn p(path: &str) -> RepoPath {
    RepoPath::new(path).unwrap()
}

/// A regular file holding `bytes`.
pub(crate) fn file(bytes: &[u8]) -> FileState {
    FileState::of(bytes, FileKind::Regular)
}

/// An executable file holding `bytes`.
pub(crate) fn exe(bytes: &[u8]) -> FileState {
    FileState::of(bytes, FileKind::Executable)
}

/// A link to `target`.
pub(crate) fn link(target: &str) -> FileState {
    FileState::of(target.as_bytes(), FileKind::Symlink)
}

pub(crate) fn base(files: &[(&str, FileState)]) -> MemBase {
    MemBase::from_files(files.iter().map(|(path, state)| (p(path), *state))).unwrap()
}

pub(crate) fn added(path: &str, now: FileState) -> Change {
    Change::Added { path: p(path), now }
}

pub(crate) fn removed(path: &str, was: FileState) -> Change {
    Change::Removed { path: p(path), was }
}

pub(crate) fn modified(path: &str, was: FileState, now: FileState) -> Change {
    Change::Modified {
        path: p(path),
        was,
        now,
    }
}

/// A working copy at `root`, edited through `env`.
pub(crate) struct Wc<E: Env> {
    pub(crate) env: E,
    pub(crate) root: PathBuf,
    /// The options of its statuses.
    pub(crate) options: Options,
    /// How long to wait for entries to settle: see [`Wc::settle`].
    pub(crate) wait: Duration,
}

impl<E: Env> Wc<E> {
    /// The system path of `path`, `/`-separated, under the root.
    pub(crate) fn at(&self, path: &str) -> PathBuf {
        path.split('/')
            .filter(|name| !name.is_empty())
            .fold(self.root.clone(), |out, name| out.join(name))
    }

    fn fs(&self) -> &E::Fs {
        self.env.fs()
    }

    /// Writes `bytes` to the file `path`, making its directories.
    pub(crate) fn write(&self, path: &str, bytes: &[u8]) {
        let at = self.at(path);
        self.fs().create_dir_all(at.parent().unwrap()).unwrap();
        let options = OpenOptions {
            truncate: true,
            ..OpenOptions::create()
        };
        let file = self.fs().open(&at, &options).unwrap();
        file.write_all_at(bytes, 0).unwrap();
    }

    /// Overwrites the start of the file `path` with `bytes`, leaving its length alone if
    /// they fit.
    pub(crate) fn overwrite(&self, path: &str, bytes: &[u8]) {
        let file = self
            .fs()
            .open(&self.at(path), &OpenOptions::read_write())
            .unwrap();
        file.write_all_at(bytes, 0).unwrap();
    }

    pub(crate) fn mkdir(&self, path: &str) {
        self.fs().create_dir_all(&self.at(path)).unwrap();
    }

    /// Removes the file or link `path`.
    pub(crate) fn remove(&self, path: &str) {
        self.fs().remove_file(&self.at(path)).unwrap();
    }

    /// Removes `path` and everything under it.
    pub(crate) fn remove_tree(&self, path: &str) {
        remove_tree(self.fs(), &self.at(path));
    }

    pub(crate) fn rename(&self, from: &str, to: &str) {
        self.fs().rename(&self.at(from), &self.at(to)).unwrap();
    }

    /// Makes a link at `path` to `target`; `false` if the system refuses links (Windows,
    /// without the privilege), after saying so.
    pub(crate) fn link(&self, target: &str, path: &str) -> bool {
        let at = self.at(path);
        self.fs().create_dir_all(at.parent().unwrap()).unwrap();
        match self.fs().symlink(Path::new(target), &at) {
            Ok(()) => true,
            Err(error) if cfg!(windows) && error.raw_os_error() == Some(1314) => {
                println!("links are refused here ({error}): the cases with links are skipped");
                false
            }
            Err(error) => panic!("can't make the link {path}: {error}"),
        }
    }

    pub(crate) fn set_executable(&self, path: &str, executable: bool) {
        self.fs()
            .set_executable(&self.at(path), executable)
            .unwrap();
    }

    /// Whether the files here have an executable bit.
    pub(crate) fn has_executable_bit(&self) -> bool {
        self.write(".probe", b"");
        let bit = self.fs().metadata(&self.at(".probe")).unwrap().executable;
        self.remove(".probe");
        bit.is_some()
    }

    /// Waits until entries made now are settled.
    pub(crate) async fn settle(&self) {
        if !self.wait.is_zero() {
            tokio::time::sleep(self.wait).await;
        }
    }

    /// The status against `base`, with `filter` and `cache`.
    pub(crate) async fn try_status<F: Filter>(
        &self,
        base: &MemBase,
        filter: &F,
        cache: &mut StatCache,
    ) -> Result<Status, StatusError<std::convert::Infallible>> {
        urd_wc::status(&self.env, &self.root, base, filter, cache, &self.options).await
    }

    pub(crate) async fn status<F: Filter>(
        &self,
        base: &MemBase,
        filter: &F,
        cache: &mut StatCache,
    ) -> Status {
        self.try_status(base, filter, cache).await.unwrap()
    }
}

/// Writes the file at `path` to hold `bytes`, making it if need be.
pub(crate) fn write_file<F: Fs>(fs: &F, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let options = OpenOptions {
        truncate: true,
        ..OpenOptions::create()
    };
    fs.open(path, &options)?.write_all_at(bytes, 0)
}

/// Writes `bytes` over the start of the file at `path`, which must exist.
pub(crate) fn overwrite_file<F: Fs>(fs: &F, path: &Path, bytes: &[u8]) -> io::Result<()> {
    fs.open(path, &OpenOptions::read_write())?
        .write_all_at(bytes, 0)
}

/// Removes `path` and everything under it.
pub(crate) fn remove_tree<F: Fs>(fs: &F, path: &Path) {
    match fs.metadata(path).unwrap().kind {
        EntryKind::Dir => {
            for entry in fs.read_dir(path).unwrap() {
                remove_tree(fs, &path.join(&entry.name));
            }
            fs.remove_dir(path).unwrap();
        }
        _ => fs.remove_file(path).unwrap(),
    }
}

pub(crate) fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// Runs `test` on a working copy on the real disk, in a new temporary directory removed
/// after, with a `settle` of zero: real times are coarse.
pub(crate) fn with_real_wc<F, Fut>(test: F)
where
    F: FnOnce(Wc<RealEnv>) -> Fut,
    Fut: Future<Output = ()>,
{
    let env = RealEnv::new();
    let mut name = String::from("urd-wc-");
    for byte in env.random_u64().unwrap().to_le_bytes() {
        write!(name, "{byte:02x}").unwrap();
    }
    let root: PathBuf = std::env::temp_dir().join(name);
    env.fs().create_dir_all(&root).unwrap();
    let wc = Wc {
        env: env.clone(),
        root: root.clone(),
        options: Options::default().with_settle(Duration::ZERO),
        wait: Duration::ZERO,
    };
    let runtime = runtime();
    runtime.block_on(test(wc));
    drop(runtime);
    remove_tree(env.fs(), &root);
}

/// Runs `script` as a client of a simulation from `builder`, and fails if it fails.
pub(crate) fn in_sim<F, Fut>(builder: SimBuilder, script: F)
where
    F: FnOnce(SimEnv) -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let mut sim = builder
        .epoch(epoch())
        .duration(Duration::from_hours(24))
        .tick(Duration::from_millis(10))
        .build();
    sim.client("c", |env| async move {
        script(env).await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

/// A working copy at `/wc` in the simulation, with the default options.
pub(crate) fn sim_wc(env: SimEnv) -> Wc<SimEnv> {
    let wc = Wc {
        env,
        root: PathBuf::from("/wc"),
        options: Options::default(),
        wait: Options::DEFAULT_SETTLE + Duration::from_secs(1),
    };
    wc.mkdir("");
    wc
}

type Script = Box<dyn FnOnce(SimEnv) -> Pin<Box<dyn Future<Output = ()>>>>;

/// The name of the simulated machine.
pub(crate) const HOST: &str = "h";

/// A simulated machine whose one process runs the scripts it is given, one after the
/// other, until it crashes or restarts.
pub(crate) struct Machine {
    pub(crate) sim: Sim<'static>,
    next: Rc<RefCell<Option<Script>>>,
    done: Rc<Cell<bool>>,
}

impl Machine {
    /// A machine whose simulation steps by 10 ms.
    pub(crate) fn new(builder: SimBuilder) -> Self {
        Self::with_tick(builder, Duration::from_millis(10))
    }

    /// A machine whose simulation steps by `tick`.
    pub(crate) fn with_tick(builder: SimBuilder, tick: Duration) -> Self {
        let mut sim = builder
            .epoch(epoch())
            .duration(Duration::from_hours(24))
            .tick(tick)
            .build();
        let next: Rc<RefCell<Option<Script>>> = Rc::default();
        let done = Rc::new(Cell::new(false));
        let (take, finished) = (next.clone(), done.clone());
        sim.host(HOST, move |env| {
            let (take, finished) = (take.clone(), finished.clone());
            async move {
                loop {
                    let script = take.borrow_mut().take();
                    if let Some(script) = script {
                        script(env.clone()).await;
                        finished.set(true);
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        })
        .unwrap();
        Self { sim, next, done }
    }

    /// Starts `script` in the machine's process, and returns at once: the caller steps
    /// the simulation.
    pub(crate) fn start<F, Fut>(&mut self, script: F)
    where
        F: FnOnce(SimEnv) -> Fut + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        *self.next.borrow_mut() = Some(Box::new(move |env| Box::pin(script(env))));
        self.done.set(false);
    }

    /// Runs `script` in the machine's process, and returns what it returns.
    pub(crate) fn run<T, F, Fut>(&mut self, script: F) -> T
    where
        F: FnOnce(SimEnv) -> Fut + 'static,
        Fut: Future<Output = T> + 'static,
        T: 'static,
    {
        let out = Rc::new(RefCell::new(None));
        let put = out.clone();
        *self.next.borrow_mut() = Some(Box::new(move |env| {
            Box::pin(async move {
                let value = script(env).await;
                *put.borrow_mut() = Some(value);
            })
        }));
        self.done.set(false);
        while !self.done.get() {
            self.sim.step().unwrap();
        }
        out.take().unwrap()
    }

    /// Cuts the power, then starts the machine again.
    pub(crate) fn crash(&mut self) {
        self.sim.crash(HOST).unwrap();
        self.sim.restart(HOST).unwrap();
    }

    pub(crate) fn set_faults(&mut self, faults: DiskFaults) {
        self.sim.set_disk_faults(HOST, faults).unwrap();
    }
}

/// Syncs every file and directory under `dir`, `dir` included.
pub(crate) fn sync_tree<F: Fs>(fs: &F, dir: &Path) -> io::Result<()> {
    for entry in fs.read_dir(dir)? {
        let path = dir.join(&entry.name);
        match entry.kind {
            EntryKind::Dir => sync_tree(fs, &path)?,
            EntryKind::File => fs.open(&path, &OpenOptions::read_write())?.sync_data()?,
            EntryKind::Symlink | EntryKind::Other => {}
        }
    }
    fs.sync_dir(dir)
}
