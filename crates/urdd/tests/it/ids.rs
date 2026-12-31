//! Repositories by permanent id: a folder of repositories by name is converted at its first
//! start, once, and a start cut anywhere is finished by the next; a repository is made with
//! its name and its first grants whole or not at all, whatever the cut, and a failure while
//! the server runs undoes what was done; the users' files name repositories by id.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use common::keys::TestKey;
use common::{Scratch, folder_with, read_file, run, write_file};
use urd_auth::Op;
use urd_env::real::RealFs;
use urd_env::{Boot, DirEntry, EntryKind, Env, Fs, LockKind, Metadata, OpenOptions, RealEnv};
use urdd::making::{self, MakeError, Making};
use urdd::registry::{self, Registry};
use urdd::roster::Roster;
use urdd::users::{self, UserName};
use urdd::{Config, FolderError, RepoName, folder};

/// How a cut file system fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    /// Every change from the `n`th on: a crash there.
    From(usize),
    /// The `n`th change alone: a failure the program goes on from.
    Only(usize),
}

/// The real file system, whose changes fail as its [`Cut`] says: each file opened to be
/// written, each directory made or synced, each rename and removal is a change, counted.
#[derive(Clone)]
struct CutFs {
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
    fn reached(&self) -> bool {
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
struct CutEnv {
    env: RealEnv,
    fs: CutFs,
}

impl CutEnv {
    fn new(cut: Cut) -> Self {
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
fn copy_dir(from: &Path, to: &Path) {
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
fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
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

/// The names of the entries of the directory `dir`, in order; none if it is not there.
fn entries(dir: &Path) -> Vec<String> {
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

/// The repositories of the folder of before ids, each with what it holds beside its stores.
const OLD: [&str; 4] = [
    "mono",
    "team/web",
    "team/app",
    // A name that reads as an id: still a name.
    "00ff10a0b1c2d3e4f5a6b7c8d9e0f1a2",
];

/// A data folder as a version of before ids left it: each repository of [`OLD`] in the
/// directory of its name, with no record, a file `mark` in it that tells which it is; and
/// the user `ada`, whose file names repositories by name, one of them not there.
async fn old_folder() -> (Scratch, PathBuf) {
    let (scratch, dir) = folder_with(&Config::default(), &OLD).await;
    let env = RealEnv::new();
    let registry = Registry::load(&env, &dir).await.unwrap();
    let repos = dir.join(folder::REPOS_DIR);
    for name in OLD {
        let id = registry.id_of(name).unwrap();
        let from = folder::repo_dir(&dir, id);
        let to = RepoName::new(name).unwrap().dir_in(&repos);
        env.fs()
            .remove_file(&from.join(registry::RECORD_FILE))
            .unwrap();
        write_file(&from.join("mark"), name.as_bytes());
        env.fs().create_dir_all(to.parent().unwrap()).unwrap();
        env.fs().rename(&from, &to).unwrap();
    }
    let key = TestKey::new(1, "ada@laptop").line();
    env.fs().create_dir_all(&users::users_dir(&dir)).unwrap();
    write_file(
        &users::users_dir(&dir).join("ada.toml"),
        format!(
            "users = [\"team/app\"]\n\n[grants]\n\"*\" = \"read\"\nmono = \"write\"\n\
             \"team/web\" = \"admin\"\ngone = \"write\"\n\n[[keys]]\nkey = \"{key}\"\n\
             scope = [\"team/web\", \"mono\", \"gone\"]\n"
        )
        .as_bytes(),
    );
    (scratch, dir)
}

/// Checks that the data folder `dir` is the folder of [`old_folder`] converted: each
/// repository of [`OLD`] by id, whole, with its mark; nothing else in `repos/` and `tmp/`;
/// `ada` by ids, without the repository that is not there.
async fn assert_converted(dir: &Path) {
    let env = RealEnv::new();
    let registry = Registry::load(&env, dir).await.unwrap();
    let (listed, _) = registry.list(None, usize::MAX, |_| true);
    let mut names: Vec<&str> = listed.iter().map(|e| e.record.name.as_str()).collect();
    names.sort_unstable();
    let mut old = OLD.to_vec();
    old.sort_unstable();
    assert_eq!(names, old);
    let mut ids: Vec<String> = listed.iter().map(|e| e.record.id.to_string()).collect();
    ids.sort_unstable();
    assert_eq!(entries(&dir.join(folder::REPOS_DIR)), ids);
    assert_eq!(entries(&dir.join(folder::TMP_DIR)), Vec::<String>::new());
    for entry in &listed {
        let at = folder::repo_dir(dir, entry.record.id);
        assert_eq!(
            read_file(&at.join("mark")).unwrap(),
            entry.record.name.as_str().as_bytes()
        );
        assert!(read_file(&at.join(folder::STORE_DIR).join("format")).is_ok());
        assert!(!entry.record.public);
        assert_eq!(entry.record.made_by, "");
    }
    let roster = Roster::load_with(&env, dir, Arc::new(registry))
        .await
        .unwrap();
    let ada = roster
        .fresh(&env, dir, &UserName::new("ada").unwrap())
        .await
        .unwrap()
        .unwrap();
    let grants: Vec<(&str, Op)> = ada.grants.iter().map(|(r, op)| (r.as_str(), *op)).collect();
    assert_eq!(
        grants,
        [
            ("*", Op::Read),
            ("mono", Op::Write),
            ("team/web", Op::Admin)
        ]
    );
    assert_eq!(ada.users.iter().collect::<Vec<_>>(), ["team/app"]);
    assert_eq!(
        ada.keys[0].scope.iter().collect::<Vec<_>>(),
        ["mono", "team/web"]
    );
    let text =
        String::from_utf8(read_file(&users::users_dir(dir).join("ada.toml")).unwrap()).unwrap();
    assert!(text.contains("format = 2\n"), "{text}");
    assert!(!text.contains("\"mono\""), "{text}");
}

#[test]
fn a_folder_of_repositories_by_name_is_converted_at_its_first_start_once() {
    run(async {
        let (_scratch, dir) = old_folder().await;
        let env = RealEnv::new();
        folder::prepare(&env, &dir).await.unwrap();
        assert_converted(&dir).await;
        // Again: nothing to do, nothing changed.
        let before = files(&dir);
        folder::prepare(&env, &dir).await.unwrap();
        assert_eq!(files(&dir), before);
        // And the server starts on it, its repositories reached by name.
        let server = common::Running::start(&dir).await;
        let names = server.admin().list().await.unwrap();
        let mut old = OLD.map(str::to_owned).to_vec();
        old.sort_unstable();
        assert_eq!(names, old);
        server.stop().await;
    });
}

#[test]
fn a_conversion_cut_anywhere_is_finished_by_the_next_start() {
    run(async {
        let (scratch, old) = old_folder().await;
        let mut cuts = 0;
        for n in 0.. {
            let dir = scratch.dir.join(format!("cut-{n}"));
            copy_dir(&old, &dir);
            let cut = CutEnv::new(Cut::From(n));
            let started = folder::prepare(&cut, &dir).await;
            if !cut.fs.reached() {
                started.unwrap();
                break;
            }
            folder::prepare(&RealEnv::new(), &dir).await.unwrap();
            assert_converted(&dir).await;
            cuts += 1;
        }
        assert!(cuts > 20, "{cuts} cuts");
    });
}

#[test]
fn two_records_of_one_name_stop_the_start() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let env = RealEnv::new();
        let registry = Registry::load(&env, &dir).await.unwrap();
        let id = registry.id_of("mono").unwrap();
        let twin = "0123456789abcdef0123456789abcdef";
        let at = dir.join(folder::REPOS_DIR).join(twin);
        copy_dir(&folder::repo_dir(&dir, id), &at);
        let record = at.join(registry::RECORD_FILE);
        let text = String::from_utf8(read_file(&record).unwrap()).unwrap();
        write_file(&record, text.replace(&id.to_string(), twin).as_bytes());
        let error = folder::prepare(&env, &dir).await.unwrap_err();
        assert!(
            matches!(&error, FolderError::Invalid { why, .. } if why.contains("named \"mono\"")),
            "{error:?}"
        );
        // A record whose id is not its directory's name stops it too.
        write_file(&record, text.as_bytes());
        let error = folder::prepare(&env, &dir).await.unwrap_err();
        assert!(
            matches!(&error, FolderError::Invalid { why, .. } if why.contains("is there already")),
            "{error:?}"
        );
    });
}

/// A folder with the repository `mono` and the users `ada` and `bob`.
async fn folder_of_two() -> (Scratch, PathBuf) {
    let (scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
    let env = RealEnv::new();
    for name in ["ada", "bob"] {
        users::add(&env, &dir, name, users::PROGRAM).await.unwrap();
    }
    (scratch, dir)
}

/// `web`, private, with `ada` writing and `bob` reading, made by `forge`.
fn web() -> Making {
    Making {
        name: RepoName::new("web").unwrap(),
        public: false,
        grants: vec![
            (UserName::new("ada").unwrap(), Op::Write),
            (UserName::new("bob").unwrap(), Op::Read),
        ],
        by: "forge".to_owned(),
    }
}

/// Whether the data folder `dir`, started, holds `web` with its grants (`true`), or neither
/// (`false`); panics on anything between.
async fn web_is_there(dir: &Path) -> bool {
    let env = RealEnv::new();
    let registry = folder::prepare(&env, dir).await.unwrap();
    assert_eq!(entries(&dir.join(folder::TMP_DIR)), Vec::<String>::new());
    let (listed, _) = registry.list(None, usize::MAX, |_| true);
    let mut ids: Vec<String> = listed.iter().map(|e| e.record.id.to_string()).collect();
    ids.sort_unstable();
    assert_eq!(entries(&dir.join(folder::REPOS_DIR)), ids);
    let roster = Roster::load_with(&env, dir, Arc::clone(&registry))
        .await
        .unwrap();
    let grant = |user: &str| {
        let roster = Arc::clone(&roster);
        let user = UserName::new(user).unwrap();
        async move {
            let found = roster
                .fresh(&RealEnv::new(), dir, &user)
                .await
                .unwrap()
                .unwrap();
            found.grants.get("web").copied()
        }
    };
    let (ada, bob) = (grant("ada").await, grant("bob").await);
    if let Some(entry) = registry.found("web") {
        assert_eq!((ada, bob), (Some(Op::Write), Some(Op::Read)));
        assert_eq!(entry.record.made_by, "forge");
        return true;
    }
    assert_eq!((ada, bob), (None, None));
    for user in ["ada", "bob"] {
        let text = read_file(&users::users_dir(dir).join(format!("{user}.toml"))).unwrap();
        assert!(!String::from_utf8(text).unwrap().contains("# web"));
    }
    false
}

#[test]
fn a_repository_is_made_with_its_first_grants_or_not_at_all_whatever_the_cut() {
    run(async {
        let (scratch, folder) = folder_of_two().await;
        let (mut made, mut none) = (0, 0);
        for n in 0.. {
            let dir = scratch.dir.join(format!("cut-{n}"));
            copy_dir(&folder, &dir);
            let cut = CutEnv::new(Cut::From(n));
            let answer = making::make_on_folder(&cut, &dir, &web()).await;
            if !cut.fs.reached() {
                answer.unwrap();
                assert!(web_is_there(&dir).await);
                break;
            }
            assert!(answer.is_err(), "cut at {n}");
            if web_is_there(&dir).await {
                made += 1;
                continue;
            }
            none += 1;
            // Made again after the start: as if never tried.
            making::make_on_folder(&RealEnv::new(), &dir, &web())
                .await
                .unwrap();
            assert!(web_is_there(&dir).await, "cut at {n}");
        }
        // A cut once the marker is removed, in its sync, leaves it made.
        assert!(
            none > 20 && made >= 1,
            "{none} cuts left none, {made} left it made"
        );
    });
}

#[test]
fn a_failure_while_making_undoes_what_was_done() {
    run(async {
        let (scratch, folder) = folder_of_two().await;
        for n in 0.. {
            let dir = scratch.dir.join(format!("fail-{n}"));
            copy_dir(&folder, &dir);
            let before = entries(&dir.join(folder::REPOS_DIR));
            let fail = CutEnv::new(Cut::Only(n));
            let answer = making::make_on_folder(&fail, &dir, &web()).await;
            if !fail.fs.reached() {
                answer.unwrap();
                break;
            }
            match answer {
                // A failure the making does not see: a sync of the start, which may fail.
                Ok(_) => assert!(web_is_there(&dir).await),
                Err(error) => {
                    // Undone before the next start: nothing of it on the disk.
                    assert_eq!(
                        entries(&dir.join(folder::REPOS_DIR)),
                        before,
                        "{n}: {error}"
                    );
                    assert!(!web_is_there(&dir).await, "{n}");
                }
            }
        }
    });
}

#[test]
fn a_repeated_making_says_who_made_the_repository() {
    run(async {
        let (_scratch, dir) = folder_of_two().await;
        let env = RealEnv::new();
        let id = making::make_on_folder(&env, &dir, &web()).await.unwrap();
        let error = making::make_on_folder(&env, &dir, &web())
            .await
            .unwrap_err();
        assert!(
            matches!(&error, MakeError::Exists { id: found, made_by } if *found == id && made_by == "forge"),
            "{error:?}"
        );
        // A first grant of no user makes nothing.
        let mut nobody = web();
        nobody.name = RepoName::new("app").unwrap();
        nobody
            .grants
            .push((UserName::new("carol").unwrap(), Op::Read));
        let error = making::make_on_folder(&env, &dir, &nobody)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, MakeError::NoUser(user) if user == "carol"),
            "{error:?}"
        );
        let registry = folder::prepare(&env, &dir).await.unwrap();
        assert!(registry.get("app").is_none());
    });
}
