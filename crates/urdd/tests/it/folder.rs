//! The data folder on a disk that fails: each failure is told with what was being done and
//! where, and a file or a directory that is missing is no failure; a file is written whole
//! over a draft left behind, its directory synced; a file is read up to its limit and no
//! further; the repositories are listed in pages.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::error::Error as _;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use common::{Scratch, folder_with, listed_repo, read_file, run, write_file};
use urd_env::real::RealFs;
use urd_env::{Boot, DirEntry, Env, Fs, LockKind, Metadata, OpenOptions, RealEnv};
use urd_local::FORMAT_FILE;
use urdd::config::{self, ConfigError};
use urdd::registry::{self, Registry};
use urdd::{Config, FolderError, RepoName, admin, folder};

/// What a failing operation says.
const REFUSED: &str = "refused on purpose";

/// An operation of the file system that a test makes fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Open,
    Metadata,
    ReadDir,
    RemoveFile,
}

/// The real file system, whose operations fail where a test says, with an error that is not
/// "not found"; and which records the directories it syncs.
#[derive(Clone, Default)]
struct Faulty {
    failing: Arc<Mutex<Vec<(Op, PathBuf)>>>,
    synced: Arc<Mutex<Vec<PathBuf>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Faulty {
    /// Makes `op` fail on `path`.
    fn fail(&self, op: Op, path: &Path) {
        lock(&self.failing).push((op, path.to_path_buf()));
    }

    /// The directories synced since the last call.
    fn take_synced(&self) -> Vec<PathBuf> {
        std::mem::take(&mut *lock(&self.synced))
    }

    fn check(&self, op: Op, path: &Path) -> io::Result<()> {
        if lock(&self.failing)
            .iter()
            .any(|(failing, at)| *failing == op && at == path)
        {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, REFUSED));
        }
        Ok(())
    }
}

impl Fs for Faulty {
    type File = <RealFs as Fs>::File;
    type Lock = <RealFs as Fs>::Lock;

    fn open(&self, path: &Path, options: &OpenOptions) -> io::Result<Self::File> {
        self.check(Op::Open, path)?;
        RealFs.open(path, options)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        RealFs.create_dir_all(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.check(Op::ReadDir, path)?;
        RealFs.read_dir(path)
    }

    fn read_dir_with_metadata(&self, path: &Path) -> io::Result<Vec<(OsString, Metadata)>> {
        RealFs.read_dir_with_metadata(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        RealFs.rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.check(Op::RemoveFile, path)?;
        RealFs.remove_file(path)
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        RealFs.remove_dir(path)
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        lock(&self.synced).push(path.to_path_buf());
        RealFs.sync_dir(path)
    }

    fn sync_fs(&self, path: &Path) -> io::Result<()> {
        RealFs.sync_fs(path)
    }

    fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        self.check(Op::Metadata, path)?;
        RealFs.metadata(path)
    }

    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        RealFs.read_link(path)
    }

    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        RealFs.symlink(target, link)
    }

    fn set_executable(&self, path: &Path, executable: bool) -> io::Result<()> {
        RealFs.set_executable(path, executable)
    }

    fn try_lock(&self, path: &Path, kind: LockKind) -> io::Result<Option<Self::Lock>> {
        RealFs.try_lock(path, kind)
    }
}

/// The real world, with a [`Faulty`] file system.
#[derive(Clone, Default)]
struct FaultyEnv {
    env: RealEnv,
    fs: Faulty,
}

impl Env for FaultyEnv {
    type Fs = Faulty;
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

/// The environment whose operation `op` on `path` fails.
fn failing(op: Op, path: &Path) -> FaultyEnv {
    let env = FaultyEnv::default();
    env.fs.fail(op, path);
    env
}

/// The error of `result`, which must have failed.
fn failure<T>(result: Result<T, FolderError>) -> FolderError {
    match result {
        Ok(_) => panic!("it did not fail"),
        Err(error) => error,
    }
}

/// Checks that `error` is the failure of the disk while it did `doing` to `path`, and that
/// the error of the disk is its source.
#[track_caller]
fn assert_disk(error: &FolderError, doing: &str, path: &Path) {
    match error {
        FolderError::Io {
            doing: done,
            path: at,
            error: disk,
        } => {
            assert_eq!((*done, at.as_path()), (doing, path), "{error}");
            assert_eq!(disk.kind(), io::ErrorKind::PermissionDenied, "{error}");
        }
        other => panic!("not a failure of the disk: {other:?}"),
    }
    assert_eq!(
        error.to_string(),
        format!("can't {doing} {}: {REFUSED}", path.display())
    );
    let source = error
        .source()
        .and_then(|source| source.downcast_ref::<io::Error>())
        .expect("the error of the disk");
    assert_eq!(source.to_string(), REFUSED);
}

#[test]
fn a_failure_of_the_disk_is_told_with_what_was_done_and_where() {
    run(async {
        let scratch = Scratch::new();
        let dir = scratch.dir.join("data");
        let file = dir.join(config::FILE_NAME);
        let config = Config::default();
        // The making of a folder: whether one is there, its directory, its key's draft.
        for (op, path, doing) in [
            (Op::Metadata, file.clone(), "look at"),
            (Op::Metadata, dir.clone(), "look at"),
            (Op::RemoveFile, dir.join("root.key.new"), "remove"),
        ] {
            let error = failure(folder::init(&failing(op, &path), &dir, &config).await);
            assert_disk(&error, doing, &path);
        }
        folder::init(&RealEnv::new(), &dir, &config).await.unwrap();

        // Its configuration read, its lock taken.
        let error = failure(folder::read_config(&failing(Op::Open, &file), &dir).await);
        assert_disk(&error, "read", &file);
        let error = failure(folder::try_lock(&failing(Op::Metadata, &file), &dir).await);
        assert_disk(&error, "look at", &file);

        // The start, where the repositories can't be listed.
        let repos = dir.join(folder::REPOS_DIR);
        let error = failure(folder::prepare(&failing(Op::ReadDir, &repos), &dir).await);
        assert_disk(&error, "list", &repos);

        // A repository made where its directory can't be looked at, then whose record
        // can't be read.
        let name = RepoName::new("mono").unwrap();
        admin::create(&RealEnv::new(), &dir, name.as_str())
            .await
            .unwrap();
        let at = folder::find(&RealEnv::new(), &dir, &name)
            .await
            .unwrap()
            .unwrap();
        let record = at.join(registry::RECORD_FILE);
        let error = failure(Registry::load(&failing(Op::Metadata, &record), &dir).await);
        assert_disk(&error, "look at", &record);
        let error = failure(Registry::load(&failing(Op::Open, &record), &dir).await);
        assert_disk(&error, "read", &record);
        assert!(read_file(&at.join(folder::STORE_DIR).join(FORMAT_FILE)).is_ok());
    });
}

#[test]
fn a_missing_file_or_directory_is_no_failure() {
    run(async {
        let env = RealEnv::new();
        let scratch = Scratch::new();
        // No configuration: no folder.
        let error = failure(folder::try_lock(&env, &scratch.dir).await);
        assert!(
            matches!(&error, FolderError::NotAFolder { dir } if *dir == scratch.dir),
            "{error:?}"
        );
        assert!(error.source().is_none());
        // No directory of repositories: none.
        let none = Registry::load(&env, &scratch.dir).await.unwrap();
        assert_eq!(none.list((None, 10), false, |_| true).0.len(), 0);
        // No repository there, nor below a file.
        let (_scratch, dir) = folder_with(&Config::default(), &[]).await;
        write_file(&dir.join(folder::REPOS_DIR).join("file"), b"");
        for name in ["mono", "file/below"] {
            let name = RepoName::new(name).unwrap();
            let found = folder::find(&env, &dir, &name).await.unwrap();
            assert!(found.is_none(), "{name}");
        }
    });
}

#[test]
fn a_file_is_written_whole_over_a_draft_left_behind_and_its_directory_synced() {
    run(async {
        let scratch = Scratch::new();
        let dir = scratch.dir.join("data");
        let config = Config::default();
        // A making cut short left drafts longer than what is written now.
        RealFs.create_dir_all(&dir).unwrap();
        let long = vec![b'#'; 100 << 10];
        for name in [config::FILE_NAME, folder::REVOKED_FILE] {
            write_file(&dir.join(format!("{name}.new")), &long);
        }
        folder::init(&RealEnv::new(), &dir, &config).await.unwrap();
        assert_eq!(
            read_file(&dir.join(config::FILE_NAME)).unwrap(),
            config.to_toml().as_bytes()
        );
        let revoked = read_file(&dir.join(folder::REVOKED_FILE)).unwrap();
        assert!(revoked.starts_with(b"# Revoked tokens"));
        assert!(revoked.ends_with(b"\n"));

        // A file written is durable in its directory.
        let env = FaultyEnv::default();
        folder::write_serving(&env, &dir, "127.0.0.1:1", "127.0.0.1:2")
            .await
            .unwrap();
        assert_eq!(env.fs.take_synced(), std::slice::from_ref(&dir));
        assert_eq!(
            folder::read_admin(&env, &dir).await.unwrap().as_deref(),
            Some("127.0.0.1:2")
        );
    });
}

#[test]
fn a_configuration_is_read_up_to_its_limit_and_no_further() {
    run(async {
        let env = RealEnv::new();
        let (_scratch, dir) = folder_with(&Config::default(), &[]).await;
        let file = dir.join(config::FILE_NAME);
        let limit = usize::try_from(config::MAX_FILE_LEN).unwrap();
        let config = Config {
            limits: urdd::Limits {
                calls: 7,
                ..urdd::Limits::default()
            },
            ..Config::default()
        };
        let mut text = config.to_toml().into_bytes();
        text.resize(limit, b'\n');
        write_file(&file, &text);
        assert_eq!(folder::read_config(&env, &dir).await.unwrap(), config);
        text.push(b'\n');
        write_file(&file, &text);
        let error = failure(folder::read_config(&env, &dir).await);
        match &error {
            FolderError::Io { doing, path, error } => {
                assert_eq!((*doing, path), ("read", &file));
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert_eq!(
                    error.to_string(),
                    format!("{} bytes, more than the {limit} read", limit + 1)
                );
            }
            other => panic!("{other:?}"),
        }
        // A configuration that is not one is said so, its error the source.
        write_file(&file, b"[limits]\ncalls = 0\n");
        let error = failure(folder::read_config(&env, &dir).await);
        let config_error = error
            .source()
            .and_then(|source| source.downcast_ref::<ConfigError>())
            .expect("the error of the configuration");
        assert_eq!(config_error.key.as_deref(), Some("limits.calls"));
        assert_eq!(
            error.to_string(),
            format!("{}: {config_error}", file.display())
        );
    });
}

#[test]
fn the_repositories_are_listed_in_pages() {
    run(async {
        let env = RealEnv::new();
        let (_scratch, dir) = folder_with(&Config::default(), &[]).await;
        // The longest name there is: none is below it.
        let longest = ["a", "b", "c", "d"]
            .map(|letter| letter.repeat(63))
            .join("/");
        assert_eq!(longest.len(), 255);
        for name in ["a", "b", "c/d", "c/e", &longest] {
            listed_repo(&dir, name);
        }
        let all = ["a", &longest, "b", "c/d", "c/e"]
            .map(str::to_owned)
            .to_vec();
        let registry = folder::prepare(&env, &dir).await.unwrap();
        let list = |after: Option<&'static str>, limit| {
            let (page, more) = registry.list((after, limit), false, |_| true);
            let names: Vec<String> = page
                .iter()
                .map(|entry| entry.record.name.as_str().to_owned())
                .collect();
            std::future::ready(Ok::<_, ()>((names, more)))
        };
        assert_eq!(list(None, 10).await.unwrap(), (all.clone(), false));
        // A page of all but the last, then one of exactly all.
        assert_eq!(list(None, 4).await.unwrap(), (all[..4].to_vec(), true));
        assert_eq!(list(None, 5).await.unwrap(), (all.clone(), false));
        // Pages after a name: from the next.
        assert_eq!(list(None, 2).await.unwrap(), (all[..2].to_vec(), true));
        assert_eq!(
            list(Some("b"), 1).await.unwrap(),
            (all[3..4].to_vec(), true)
        );
        assert_eq!(
            list(Some("b"), 2).await.unwrap(),
            (all[3..].to_vec(), false)
        );
        assert_eq!(
            list(Some("bb"), 9).await.unwrap(),
            (all[3..].to_vec(), false)
        );
        assert_eq!(list(Some("c/e"), 9).await.unwrap(), (Vec::new(), false));
    });
}
