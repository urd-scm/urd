//! What the tests share: objects, a simulated machine that runs scripts in its one host,
//! readings of the trace, and a scratch directory on the real disk.

#![allow(dead_code, reason = "each test crate uses a part of the support")]

use std::cell::{Cell, RefCell};
use std::fmt::Write as _;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use urd_env::sim::{DirSync, DiskFaults, EventKind, Sim, SimBuilder, SimEnv, Trace};
use urd_env::{EntryKind, Env, Fs, RealEnv};
use urd_local::{Local, OpenError, Options};
use urd_types::Hash;
use urd_types::object::ObjectType;

/// The name of the simulated machine.
pub(crate) const HOST: &str = "h";

/// The directory of the repository on it.
pub(crate) fn repo() -> PathBuf {
    PathBuf::from("/repo")
}

/// An object: its type, bytes and id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Object {
    pub(crate) ty: ObjectType,
    pub(crate) bytes: Vec<u8>,
    pub(crate) id: Hash,
}

impl Object {
    /// Object number `n`, of `len` bytes, of a type that depends on `n`.
    pub(crate) fn numbered(n: u64, len: usize) -> Self {
        let types = [
            ObjectType::Content,
            ObjectType::Chunk,
            ObjectType::Changeset,
        ];
        let ty = types[usize::try_from(n % 3).unwrap()];
        // A simple generator, so that every byte depends on `n`.
        let mut x = n.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let bytes: Vec<u8> = (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[0]
            })
            .collect();
        Self {
            ty,
            id: ty.hash(&bytes),
            bytes,
        }
    }
}

type Script = Box<dyn FnOnce(SimEnv) -> Pin<Box<dyn Future<Output = ()>>>>;

/// A simulated machine whose one process runs the scripts it is given, one after the
/// other, until it restarts. What a script leaves running, such as a repository and its
/// tasks, keeps running between scripts.
pub(crate) struct Machine {
    pub(crate) sim: Sim<'static>,
    next: Rc<RefCell<Option<Script>>>,
    done: Rc<Cell<bool>>,
}

impl Machine {
    pub(crate) fn new(seed: u64) -> Self {
        Self::with_faults(seed, DiskFaults::default())
    }

    pub(crate) fn with_faults(seed: u64, faults: DiskFaults) -> Self {
        Self::with_disk(seed, faults, DirSync::Journal)
    }

    /// A machine whose disk has `faults`, and whose directory syncs work as `dir_sync` says.
    pub(crate) fn with_disk(seed: u64, faults: DiskFaults, dir_sync: DirSync) -> Self {
        let mut sim = SimBuilder::new(seed)
            .duration(Duration::from_hours(24))
            .dir_sync(dir_sync)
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
        sim.set_disk_faults(HOST, faults).unwrap();
        Self { sim, next, done }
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
        let deadline = self.sim.elapsed() + Duration::from_secs(3600);
        while !self.done.get() {
            assert!(self.sim.elapsed() < deadline, "the script never ends");
            self.sim.step().unwrap();
        }
        out.take().unwrap()
    }

    /// Steps the simulation for `duration`: what scripts left running runs on.
    pub(crate) fn idle(&mut self, duration: Duration) {
        self.sim.run_for(duration).unwrap();
    }

    /// Restarts the process: the disk keeps everything, synced or not.
    pub(crate) fn restart(&mut self) {
        self.sim.restart(HOST).unwrap();
    }

    /// Cuts the power, then starts the machine again.
    pub(crate) fn crash(&mut self) {
        self.sim.crash(HOST).unwrap();
        self.sim.restart(HOST).unwrap();
    }

    /// What the file at `path` holds now.
    pub(crate) fn file(&self, path: &Path) -> Option<Vec<u8>> {
        self.sim.read_file(HOST, path).unwrap()
    }

    /// The number of events in the trace so far.
    pub(crate) fn events(&self) -> usize {
        self.sim.trace().len()
    }

    /// The details of the disk events of the machine, from event `from` on.
    pub(crate) fn disk_events(&self, from: usize) -> Vec<String> {
        disk_events(&self.sim.trace(), from)
    }
}

/// The details of the disk events of the trace, from event `from` on.
pub(crate) fn disk_events(trace: &Trace, from: usize) -> Vec<String> {
    trace
        .events()
        .iter()
        .skip(from)
        .filter(|event| event.kind == EventKind::Disk)
        .map(|event| event.detail.clone())
        .collect()
}

/// The position of the first of `events` at or after `from` that starts with `start`.
pub(crate) fn find(events: &[String], from: usize, start: &str) -> Option<usize> {
    events[from..]
        .iter()
        .position(|event| event.starts_with(start))
        .map(|at| from + at)
}

/// The directories synced in `events`.
pub(crate) fn dir_syncs(events: &[String]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| event.strip_prefix("sync_dir "))
        .map(|synced| synced.split(" ->").next().unwrap().to_owned())
        .collect()
}

/// Marks the trace with a directory made at `path`, so that a test finds the moment.
pub(crate) fn mark<E: Env>(env: &E, path: &str) {
    env.fs().create_dir_all(Path::new(path)).unwrap();
}

/// Opens the repository in [`repo`] with the default options.
pub(crate) async fn open<E: Env>(env: &E) -> Result<Local<E>, OpenError> {
    Local::open(env.clone(), &repo(), Options::default()).await
}

/// Makes the repository in [`repo`] with the default options.
pub(crate) async fn init<E: Env>(env: &E) -> Result<Local<E>, OpenError> {
    Local::init(env.clone(), &repo(), Options::default()).await
}

/// Every entry under `dir`, as paths relative to it, each with its kind and, for a file,
/// its bytes; in order.
pub(crate) fn listing<F: Fs>(fs: &F, dir: &Path) -> Vec<(PathBuf, EntryKind, Option<Vec<u8>>)> {
    let mut found = Vec::new();
    list(fs, dir, Path::new(""), &mut found);
    found
}

fn list<F: Fs>(
    fs: &F,
    root: &Path,
    at: &Path,
    found: &mut Vec<(PathBuf, EntryKind, Option<Vec<u8>>)>,
) {
    for entry in fs.read_dir(&root.join(at)).unwrap() {
        let path = at.join(&entry.name);
        let bytes = (entry.kind == EntryKind::File).then(|| read(fs, &root.join(&path)));
        found.push((path.clone(), entry.kind, bytes));
        if entry.kind == EntryKind::Dir {
            list(fs, root, &path, found);
        }
    }
}

/// The bytes of the file at `path`.
pub(crate) fn read<F: Fs>(fs: &F, path: &Path) -> Vec<u8> {
    use urd_env::{File as _, OpenOptions};
    let file = fs.open(path, &OpenOptions::read_only()).unwrap();
    let mut bytes = vec![0; usize::try_from(file.len().unwrap()).unwrap()];
    file.read_exact_at(&mut bytes, 0).unwrap();
    bytes
}

/// Writes `bytes` at `path`, durably, making its directory if need be.
pub(crate) fn write<F: Fs>(fs: &F, path: &Path, bytes: &[u8]) {
    use urd_env::{File as _, OpenOptions};
    let dir = path.parent().unwrap();
    fs.create_dir_all(dir).unwrap();
    let file = fs.open(path, &OpenOptions::create()).unwrap();
    file.set_len(0).unwrap();
    file.write_all_at(bytes, 0).unwrap();
    file.sync_data().unwrap();
    fs.sync_dir(dir).unwrap();
    for parent in dir.ancestors().skip(1) {
        if !parent.as_os_str().is_empty() {
            fs.sync_dir(parent).unwrap();
        }
    }
}

/// Runs `test` as the one client of a simulation of `seed`, and returns what it returned.
pub(crate) fn in_sim<T, F, Fut>(seed: u64, test: F) -> T
where
    T: 'static,
    F: FnOnce(SimEnv) -> Fut + 'static,
    Fut: Future<Output = T> + 'static,
{
    let mut machine = Machine::new(seed);
    machine.run(test)
}

/// Whether `error` is a disk error at `path` of the kind `kind`.
pub(crate) fn is_io(error: &OpenError, path: &Path, kind: io::ErrorKind) -> bool {
    matches!(error, OpenError::Io { path: at, error } if at == path && error.kind() == kind)
}

// ----- the real disk -----

/// A runtime of several threads, as in production.
pub(crate) fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// A new, empty directory under the system's temporary directory, with a short name.
pub(crate) fn scratch_dir(env: &RealEnv) -> PathBuf {
    let mut name = String::from("urd-local-");
    for byte in &env.random_u64().unwrap().to_le_bytes()[..6] {
        write!(name, "{byte:02x}").unwrap();
    }
    let dir = std::env::temp_dir().join(name);
    env.fs().create_dir_all(&dir).unwrap();
    dir
}

/// Removes `dir` and everything in it.
pub(crate) fn remove_tree(env: &RealEnv, dir: &Path) {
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
