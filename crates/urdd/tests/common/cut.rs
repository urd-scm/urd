//! A file system cut short, for the trials of a crash: the real one, whose changes fail
//! from the `n`th on, or at the `n`th alone; and what a trial reads of a folder.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    dead_code,
    reason = "tests"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use urd_env::real::RealFs;
use urd_env::{Boot, DirEntry, EntryKind, Env, Fs, LockKind, Metadata, OpenOptions, RealEnv};
use urdd::folder;

use super::{read_file, write_file};

/// How a cut file system fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cut {
    /// Every change from the `n`th on: a crash there.
    From(usize),
    /// The `n`th change alone: a failure the program goes on from.
    Only(usize),
}

/// The real file system, whose changes fail as its [`Cut`] says: each file opened to be
/// written, each directory made or synced, each rename and removal is a change, counted.
#[derive(Clone)]
pub struct CutFs {
    cut: Cut,
    changes: Arc<AtomicUsize>,
}

impl CutFs {
    fn change(&self) -> io::Result<()> {
        let n = self.changes.fetch_add(1, Ordering::SeqCst);
        let failed = match self.cut {
            Cut::From(from) => n >= from,
            Cut::Only(only) => n == only,
        };
        if failed {
            return Err(io::Error::other("cut"));
        }
        Ok(())
    }

    /// Whether the cut came: the changes reached it.
    pub fn reached(&self) -> bool {
        let at = match self.cut {
            Cut::From(n) | Cut::Only(n) => n,
        };
        self.changes.load(Ordering::SeqCst) > at
    }
}

impl Fs for CutFs {
    type File = <RealFs as Fs>::File;
    type Lock = <RealFs as Fs>::Lock;

    fn open(&self, path: &Path, options: &OpenOptions) -> io::Result<Self::File> {
        if options.write || options.create || options.create_new || options.truncate {
            self.change()?;
        }
        RealFs.open(path, options)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.change()?;
        RealFs.create_dir_all(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        RealFs.read_dir(path)
    }

    fn read_dir_with_metadata(&self, path: &Path) -> io::Result<Vec<(OsString, Metadata)>> {
        RealFs.read_dir_with_metadata(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.change()?;
        RealFs.rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.change()?;
        RealFs.remove_file(path)
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        self.change()?;
        RealFs.remove_dir(path)
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.change()?;
        RealFs.sync_dir(path)
    }

    fn sync_fs(&self, path: &Path) -> io::Result<()> {
        self.change()?;
        RealFs.sync_fs(path)
    }

    fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        RealFs.metadata(path)
    }

    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        RealFs.read_link(path)
    }

    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        self.change()?;
        RealFs.symlink(target, link)
    }

    fn set_executable(&self, path: &Path, executable: bool) -> io::Result<()> {
        self.change()?;
        RealFs.set_executable(path, executable)
    }

    fn try_lock(&self, path: &Path, kind: LockKind) -> io::Result<Option<Self::Lock>> {
        RealFs.try_lock(path, kind)
    }
}

/// The real world, with a [`CutFs`].
#[derive(Clone)]
pub struct CutEnv {
    env: RealEnv,
    pub fs: CutFs,
}

impl CutEnv {
    pub fn new(cut: Cut) -> Self {
        Self {
            env: RealEnv::new(),
            fs: CutFs {
                cut,
                changes: Arc::default(),
            },
        }
    }
}

impl Env for CutEnv {
    type Fs = CutFs;
    type Net = <RealEnv as Env>::Net;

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

/// Copies the directory `from` to `to`, which is made.
pub fn copy_dir(from: &Path, to: &Path) {
    let fs = *RealEnv::new().fs();
    fs.create_dir_all(to).unwrap();
    for entry in fs.read_dir(from).unwrap() {
        let (from, to) = (from.join(&entry.name), to.join(&entry.name));
        match entry.kind {
            EntryKind::Dir => copy_dir(&from, &to),
            _ => write_file(&to, &read_file(&from).unwrap()),
        }
    }
}

/// Every file under `dir`, by its path from `dir`, with its bytes; the folder's lock left
/// out.
pub fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![PathBuf::new()];
    let fs = *RealEnv::new().fs();
    while let Some(at) = dirs.pop() {
        for entry in fs.read_dir(&dir.join(&at)).unwrap() {
            let path = at.join(&entry.name);
            match entry.kind {
                EntryKind::Dir => dirs.push(path),
                _ if path == Path::new(folder::LOCK_FILE) => {}
                _ => {
                    let bytes = read_file(&dir.join(&path)).unwrap();
                    files.insert(path.to_string_lossy().replace('\\', "/"), bytes);
                }
            }
        }
    }
    files
}

/// The ids of the repositories of the data folder `dir`: the entries of its `repos/` but
/// the note an import leaves there.
pub fn repo_ids(dir: &Path) -> Vec<String> {
    let mut ids = entries(&dir.join(folder::REPOS_DIR));
    ids.retain(|name| name != "README");
    ids
}

/// The names of the entries of the directory `dir`, in order; none if it is not there.
pub fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = RealEnv::new().fs().read_dir(dir).map_or_else(
        |_| Vec::new(),
        |entries| {
            entries
                .into_iter()
                .map(|entry| entry.name.to_string_lossy().into_owned())
                .collect()
        },
    );
    names.sort_unstable();
    names
}
