//! A store whose name may not be durable yet: one whose making failed at the directory sync
//! that follows the rename giving it its name, and one made before the store recorded that
//! its name is durable. An opening for writing makes the name durable before it answers
//! anything, once; an opening for reading leaves the store as it found it.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use support::everything;
use urd_env::sim::{CrashMode, DirSync, DiskFaults, Sim, SimBuilder, SimEnv, SimFs};
use urd_env::{Boot, DirEntry, Env, File as _, Fs, LockKind, Metadata, OpenOptions};
use urd_meta::{
    Entry, Key, LOCAL_FILE, LocalMeta, LocalOptions, MetaBackend, MetaError, Outcome, Read, Txn,
    Write,
};

/// The name of the simulated machine.
const HOST: &str = "machine";

/// Where the tests keep their store: two directories deep, neither there before the store
/// is made, so that the making syncs the entries of both.
fn dir() -> PathBuf {
    PathBuf::from("/srv/meta")
}

fn file() -> PathBuf {
    dir().join(LOCAL_FILE)
}

async fn open(env: &SimEnv) -> Result<LocalMeta<SimEnv>, MetaError> {
    LocalMeta::open(env.clone(), &dir(), LocalOptions::default()).await
}

fn put(key: &[u8], value: &[u8]) -> Txn {
    Txn::new(Vec::new(), vec![Write::Put(key.to_vec(), value.to_vec())])
}

type Script = Box<dyn FnOnce(SimEnv) -> Pin<Box<dyn Future<Output = ()>>>>;

/// A simulated machine whose one process runs the scripts it is given, one after the
/// other, until it restarts.
struct Machine {
    sim: Sim<'static>,
    next: Rc<RefCell<Option<Script>>>,
    done: Rc<Cell<bool>>,
}

impl Machine {
    /// A machine whose directory syncs work as `dir_sync` says, and whose power cuts keep
    /// what `crash_mode` says.
    fn new(seed: u64, dir_sync: DirSync, crash_mode: CrashMode) -> Self {
        let mut sim = SimBuilder::new(seed)
            .duration(Duration::from_secs(3600))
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
        let faults = DiskFaults {
            crash_mode,
            ..DiskFaults::default()
        };
        sim.set_disk_faults(HOST, faults).unwrap();
        Self { sim, next, done }
    }

    /// Runs `script` in the machine's process, and returns what it returns.
    fn run<T, F, Fut>(&mut self, script: F) -> T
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
        let deadline = self.sim.elapsed() + Duration::from_secs(600);
        while !self.done.get() {
            assert!(self.sim.elapsed() < deadline, "the script never ends");
            self.sim.step().unwrap();
        }
        out.take().unwrap()
    }

    /// Restarts the process: the disk keeps everything, synced or not.
    fn restart(&mut self) {
        self.sim.restart(HOST).unwrap();
    }

    /// Cuts the power, then starts the machine again.
    fn crash(&mut self) {
        self.sim.crash(HOST).unwrap();
        self.sim.restart(HOST).unwrap();
    }
}

/// What the failed sync of [`FailOnceFs`] says.
const FAILURE: &str = "the sync of the store's directory failed on purpose";

/// The simulated environment, whose file system fails the next sync of one directory.
#[derive(Clone)]
struct FailOnce {
    env: SimEnv,
    fs: FailOnceFs,
}

impl FailOnce {
    /// `env`, whose next sync of `dir` fails.
    fn new(env: SimEnv, dir: PathBuf) -> Self {
        let fs = FailOnceFs {
            fs: env.fs().clone(),
            dir,
            armed: Arc::new(AtomicBool::new(true)),
        };
        Self { env, fs }
    }
}

impl Env for FailOnce {
    type Fs = FailOnceFs;
    type Net = <SimEnv as Env>::Net;

    fn now(&self) -> SystemTime {
        self.env.now()
    }

    fn fill_random(&self, buf: &mut [u8]) -> io::Result<()> {
        self.env.fill_random(buf)
    }

    fn fs(&self) -> &Self::Fs {
        &self.fs
    }

    fn net(&self) -> &Self::Net {
        self.env.net()
    }

    fn boot(&self) -> io::Result<Boot> {
        self.env.boot()
    }

    fn blocking<T, F>(&self, work: F) -> impl Future<Output = T> + Send
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.env.blocking(work)
    }
}

/// The simulated file system, whose next sync of `dir` fails, as a disk may fail it: it
/// makes nothing durable.
#[derive(Clone)]
struct FailOnceFs {
    fs: SimFs,
    dir: PathBuf,
    armed: Arc<AtomicBool>,
}

impl Fs for FailOnceFs {
    type File = <SimFs as Fs>::File;
    type Lock = <SimFs as Fs>::Lock;

    fn open(&self, path: &Path, options: &OpenOptions) -> io::Result<Self::File> {
        self.fs.open(path, options)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.fs.create_dir_all(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.fs.read_dir(path)
    }

    fn read_dir_with_metadata(&self, path: &Path) -> io::Result<Vec<(OsString, Metadata)>> {
        self.fs.read_dir_with_metadata(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.fs.rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.fs.remove_file(path)
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        self.fs.remove_dir(path)
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        if path == self.dir && self.armed.swap(false, Ordering::SeqCst) {
            return Err(io::Error::other(FAILURE));
        }
        self.fs.sync_dir(path)
    }

    fn sync_fs(&self, path: &Path) -> io::Result<()> {
        self.fs.sync_fs(path)
    }

    fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        self.fs.metadata(path)
    }

    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        self.fs.read_link(path)
    }

    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        self.fs.symlink(target, link)
    }

    fn set_executable(&self, path: &Path, executable: bool) -> io::Result<()> {
        self.fs.set_executable(path, executable)
    }

    fn try_lock(&self, path: &Path, kind: LockKind) -> io::Result<Option<Self::Lock>> {
        self.fs.try_lock(path, kind)
    }
}

/// How many seeds each test of a failed making tries, with each way of syncing directories.
const SEEDS: u64 = 100;

#[test]
fn a_store_whose_making_failed_at_its_directory_sync_keeps_every_commit_at_a_power_cut() {
    // The making renames the new store into place, then syncs its directory. When that sync
    // fails, the rename may not be durable: an opening that finds the store under its name
    // after a restart makes it durable before it answers a commit, or a power cut takes the
    // file away, with the commit.
    for (dir_sync, crash_mode) in [
        (DirSync::Journal, CrashMode::Prefix),
        (DirSync::Own, CrashMode::AnySubset),
    ] {
        let mut lost = Vec::new();
        for seed in 0..SEEDS {
            let mut machine = Machine::new(seed, dir_sync, crash_mode);
            let made = machine.run(|env| async move {
                let failing = FailOnce::new(env, dir());
                let made = LocalMeta::open(failing, &dir(), LocalOptions::default()).await;
                made.map(drop).map_err(|error| error.to_string())
            });
            assert!(
                matches!(&made, Err(why) if why.contains(FAILURE)),
                "seed {seed}: {made:?}"
            );
            machine.restart();
            let answer = machine.run(|env| async move {
                let meta = open(&env).await.unwrap();
                // Dropped without a close: the power cut comes first.
                meta.txn(put(b"k", b"v")).await.unwrap()
            });
            assert!(
                matches!(answer, Outcome::Committed { .. }),
                "seed {seed}: {answer:?}"
            );
            machine.crash();
            let found = machine.run(|env| async move {
                let meta = open(&env).await.unwrap();
                meta.get(b"k").await.unwrap().value
            });
            if found.is_none() {
                lost.push(seed);
            }
        }
        assert!(
            lost.is_empty(),
            "{dir_sync:?}, {crash_mode:?}: the making failed at the directory's sync; after a \
             restart, a commit and a power cut, the key is lost at {} seeds of {SEEDS}: {lost:?}",
            lost.len()
        );
    }
}

// ----- a store made before the store recorded that its name is durable -----

/// A store made and closed cleanly by the code from before the store recorded that its name
/// is durable: in format 1, at revision 4, holding what [`old_entries`] says.
const OLD_STORE: &[u8] = include_bytes!("../fixtures/unplaced.redb");

/// What the old store holds: `a` was put at revision 1 and deleted at revision 3.
fn old_entries() -> Read<Vec<(Key, Entry)>> {
    let entry = |value: &[u8], version| Entry {
        value: value.to_vec(),
        version,
    };
    Read {
        revision: 4,
        value: vec![
            (b"b".to_vec(), entry(b"beta", 2)),
            (b"c".to_vec(), entry(b"gamma", 4)),
        ],
    }
}

/// Puts the old store in [`dir`]: durably, or with its name not durable, as the making of
/// an older version that failed at the sync of the store's directory leaves it.
async fn put_old_store(env: &SimEnv, durably: bool) -> io::Result<()> {
    let fs = env.fs().clone();
    env.blocking(move || {
        fs.create_dir_all(&dir())?;
        fs.sync_dir(Path::new("/"))?;
        fs.sync_dir(dir().parent().unwrap())?;
        let file = fs.open(&file(), &OpenOptions::create_new())?;
        file.write_all_at(OLD_STORE, 0)?;
        file.sync_data()?;
        if durably {
            fs.sync_dir(&dir())?;
        }
        Ok(())
    })
    .await
}

/// Makes the directory `path`: an event to find in the trace.
fn mark(env: &SimEnv, path: &str) -> io::Result<()> {
    env.fs().create_dir_all(Path::new(path))
}

fn io_error(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

/// The details of the events of `sim`, and the index of the first that begins with
/// `create_dir_all {mark} `, for each of `marks`, in order.
fn between_marks(sim: &Sim<'_>, marks: &[&str]) -> (Vec<String>, Vec<usize>) {
    let details: Vec<String> = sim
        .trace()
        .events()
        .iter()
        .map(|event| event.detail.clone())
        .collect();
    let mut at = Vec::new();
    let mut from = 0;
    for mark in marks {
        let found = details[from..]
            .iter()
            .position(|detail| detail.starts_with(&format!("create_dir_all {mark} ")))
            .unwrap();
        from += found;
        at.push(from);
    }
    (details, at)
}

/// The directories synced in `details`.
fn dir_syncs(details: &[String]) -> Vec<String> {
    details
        .iter()
        .filter_map(|detail| detail.strip_prefix("sync_dir "))
        .map(|synced| synced.split(" ->").next().unwrap().to_owned())
        .collect()
}

/// How many times the store's file was synced in `details`.
fn file_syncs(details: &[String]) -> usize {
    let sync = format!("sync {} ->", file().display());
    details
        .iter()
        .filter(|detail| detail.starts_with(&sync))
        .count()
}

#[test]
fn an_old_store_keeps_its_entries_and_makes_its_name_durable_at_its_first_opening_for_writing() {
    let read = Rc::new(RefCell::new(Vec::new()));
    let record = read.clone();
    let mut sim = Sim::new(31);
    sim.client("test", move |env| async move {
        put_old_store(&env, true).await?;
        for round in 0..2 {
            mark(&env, &format!("/opening{round}"))?;
            let meta = open(&env).await.map_err(io_error)?;
            mark(&env, &format!("/opened{round}"))?;
            let found = everything(&meta).await.map_err(io_error)?;
            record.borrow_mut().push(found);
            meta.close().await.map_err(io_error)?;
        }
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();

    assert_eq!(*read.borrow(), [old_entries(), old_entries()]);
    let (details, at) = between_marks(&sim, &["/opening0", "/opened0", "/opening1", "/opened1"]);
    let (first, second) = (&details[at[0]..at[1]], &details[at[2]..at[3]]);
    // The first opening syncs the store's directory once, then commits that its name is
    // durable, in one transaction of two phases; the next finds it so, and syncs nothing
    // more than an opening of a store made today.
    assert_eq!(
        dir_syncs(first),
        [dir().display().to_string()],
        "{first:#?}"
    );
    assert_eq!(dir_syncs(second), Vec::<String>::new(), "{second:#?}");
    assert_eq!(
        file_syncs(first),
        file_syncs(second) + 2,
        "first {first:#?}, then {second:#?}"
    );
    // The commit comes after the directory's sync.
    let synced = first
        .iter()
        .position(|detail| detail.starts_with("sync_dir "))
        .unwrap();
    assert_eq!(file_syncs(&first[synced..]), 2, "{first:#?}");
}

#[test]
fn an_old_store_whose_name_is_not_durable_keeps_its_entries_and_commits_at_a_power_cut() {
    for (dir_sync, crash_mode) in [
        (DirSync::Journal, CrashMode::Prefix),
        (DirSync::Own, CrashMode::AnySubset),
    ] {
        for seed in 0..20 {
            let context = format!("{dir_sync:?}, {crash_mode:?}, seed {seed}");
            let mut machine = Machine::new(seed, dir_sync, crash_mode);
            machine.run(|env| async move { put_old_store(&env, false).await.unwrap() });
            let answer = machine.run(|env| async move {
                let meta = open(&env).await.unwrap();
                meta.txn(put(b"d", b"delta")).await.unwrap()
            });
            assert_eq!(answer, Outcome::Committed { revision: 5 }, "{context}");
            machine.crash();
            let found = machine.run(|env| async move {
                let meta = open(&env).await.unwrap();
                everything(&meta).await.unwrap()
            });
            let mut expected = old_entries();
            expected.revision = 5;
            expected.value.push((
                b"d".to_vec(),
                Entry {
                    value: b"delta".to_vec(),
                    version: 5,
                },
            ));
            assert_eq!(found, expected, "{context}");
        }
    }
}

#[test]
fn an_old_store_opens_for_reading_without_a_write_and_stays_as_it_was() {
    let read = Rc::new(RefCell::new(None));
    let record = read.clone();
    let mut sim = Sim::new(32);
    sim.client("test", move |env| async move {
        put_old_store(&env, true).await?;
        mark(&env, "/reading")?;
        let reader = LocalMeta::open_reading(env.clone(), &dir(), LocalOptions::default())
            .await
            .map_err(io_error)?
            .ok_or_else(|| io_error("a store closed cleanly opens for reading"))?;
        *record.borrow_mut() = Some(everything(&reader).await.map_err(io_error)?);
        reader.close().await.map_err(io_error)?;
        mark(&env, "/opening")?;
        let meta = open(&env).await.map_err(io_error)?;
        mark(&env, "/opened")?;
        meta.close().await.map_err(io_error)
    })
    .unwrap();
    sim.run().unwrap();

    assert_eq!(read.borrow().clone(), Some(old_entries()));
    let (details, at) = between_marks(&sim, &["/reading", "/opening", "/opened"]);
    let changes: Vec<&String> = details[at[0]..at[1]]
        .iter()
        .filter(|detail| {
            ["write ", "set_len ", "sync", "rename ", "remove_"]
                .iter()
                .any(|word| detail.starts_with(word))
        })
        .collect();
    assert_eq!(changes, Vec::<&String>::new());
    // The reader left the name to make durable to the first opening for writing.
    assert_eq!(
        dir_syncs(&details[at[1]..at[2]]),
        [dir().display().to_string()]
    );
}
