//! The files of a working copy moved from one tree to another: what a clone, a sync, a
//! switch, an undo and a restore do.
//!
//! Only the paths whose file differs between the two trees are touched, in the order of
//! paths: a file written or changed is written whole, as its kind says (a file, an
//! executable, or a symbolic link whose target is its contents, with the system's
//! separators); a file removed is removed, then each directory above it that it left
//! empty, up to the top. Where a file takes the place of a directory, the directory goes
//! first, with whatever it held; files the trees do not name are left as they are
//! elsewhere. The caller checks first that the working copy holds no change.

use std::io;
use std::path::{Path, PathBuf};

use urd_engine::{Error, RepoApi};
use urd_env::{EntryKind, Env, File as _, Fs, OpenOptions};
use urd_types::changeset::FileKind;
use urd_types::id::TreeId;
use urd_types::path::RepoPath;
use urd_types::shard::{Change, DiffError};
use urd_types::tree::{self, File};

use urd_store::{ObjectBackend, StoreFetch};
use urd_types::Hash;
use urd_types::shard::Fetch;

use crate::failure::Failure;
use crate::repo::engine_failure;
use crate::repository::Location;

/// How many files are written in one piece of blocking work.
const BATCH: usize = 256;

/// What a move of the files did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Moved {
    /// The files written.
    pub written: u64,
    /// The files removed.
    pub removed: u64,
}

/// One change to make on disk.
enum Step {
    /// Write a file of `kind` holding `bytes`.
    Write {
        path: PathBuf,
        kind: FileKind,
        bytes: Vec<u8>,
    },
    /// Remove a file.
    Remove { path: PathBuf },
}

/// The objects of a store of objects, for a reader of trees, with the errors of a
/// repository: the trees of a local repository.
pub struct StoreTrees<'a, B>(pub StoreFetch<'a, B>);

impl<B: ObjectBackend> Fetch for StoreTrees<'_, B> {
    type Error = Error;

    fn fetch(&mut self, hash: Hash) -> impl Future<Output = Result<Option<Vec<u8>>, Error>> + Send {
        let fetch = self.0.fetch(hash);
        async move {
            fetch
                .await
                .map_err(|error| Error::Failed(urd_engine::Failure::Objects(error)))
        }
    }
}

/// Moves the files of the working copy at `location` from the tree `before` to the tree
/// `after` (`None` for the tree of no file), reading both through `trees`, and the
/// contents through `api`.
///
/// # Errors
///
/// `io` if the disk fails; the failures of the calls of `api` and of `trees`.
pub async fn materialize<E: Env, A: RepoApi, F: Fetch<Error = Error> + Send>(
    env: &E,
    api: &A,
    trees: F,
    location: &Location,
    before: Option<TreeId>,
    after: Option<TreeId>,
) -> Result<Moved, Failure> {
    let mut moved = Moved::default();
    let mut diff = tree::diff_files_async(before, after, trees);
    let mut steps = Vec::new();
    loop {
        let next = diff.next().await;
        let done = next.is_none();
        if let Some(item) = next {
            let (path, change) = item.map_err(|error| diff_failure(error, location))?;
            let at = on_disk(&location.top, &path);
            match change {
                Change::Added(file) | Change::Changed { after: file, .. } => {
                    let bytes = content(api, &file, &path, location).await?;
                    steps.push(Step::Write {
                        path: at,
                        kind: file.kind,
                        bytes,
                    });
                }
                Change::Removed(_) => steps.push(Step::Remove { path: at }),
            }
        }
        if steps.len() >= BATCH || (done && !steps.is_empty()) {
            let batch = std::mem::take(&mut steps);
            let (fs, top) = (env.fs().clone(), location.top.clone());
            let did = env.blocking(move || apply(&fs, &top, batch)).await?;
            moved.written += did.written;
            moved.removed += did.removed;
        }
        if done {
            return Ok(moved);
        }
    }
}

/// The bytes of `file`, at `path`, read through `api`.
async fn content<A: RepoApi>(
    api: &A,
    file: &File,
    path: &RepoPath,
    location: &Location,
) -> Result<Vec<u8>, Failure> {
    match api.read_content(file.content).await {
        Ok(Some(bytes)) => Ok(bytes),
        Ok(None) => Err(engine_failure(
            &Error::Transport(urd_engine::Transport {
                kind: urd_engine::TransportKind::Malformed,
                detail: format!("the server lacks the contents of {path}, {}", file.content),
            }),
            location,
        )),
        Err(error) => Err(engine_failure(&error, location)),
    }
}

/// The failure of a comparison of trees through the cache.
fn diff_failure(error: DiffError<Error>, location: &Location) -> Failure {
    match error {
        DiffError::Fetch(error) => engine_failure(&error, location),
        other => crate::repo::damaged(&Shown(other.to_string()), crate::repo::store_dir(location)),
    }
}

/// An error that is its text.
#[derive(Debug)]
struct Shown(String);

impl std::fmt::Display for Shown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Shown {}

/// The path on disk of `path`, under `top`.
pub fn on_disk(top: &Path, path: &RepoPath) -> PathBuf {
    let mut at = top.to_path_buf();
    for name in path.as_str().split('/') {
        at.push(name);
    }
    at
}

/// Makes `steps` on disk, under `top`.
fn apply<F: Fs>(fs: &F, top: &Path, steps: Vec<Step>) -> Result<Moved, Failure> {
    let mut moved = Moved::default();
    for step in steps {
        match step {
            Step::Write { path, kind, bytes } => {
                write(fs, &path, kind, &bytes)
                    .map_err(|error| Failure::io("can't write", Some(&path), &error))?;
                moved.written += 1;
            }
            Step::Remove { path } => {
                remove(fs, top, &path)
                    .map_err(|error| Failure::io("can't remove", Some(&path), &error))?;
                moved.removed += 1;
            }
        }
    }
    Ok(moved)
}

/// Writes a file of `kind` holding `bytes` at `path`, in place of whatever is there.
fn write<F: Fs>(fs: &F, path: &Path, kind: FileKind, bytes: &[u8]) -> io::Result<()> {
    match fs.metadata(path) {
        Ok(found) if found.kind == EntryKind::Dir => remove_all(fs, path)?,
        // A link is replaced, never written through.
        Ok(_) => fs.remove_file(path)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                fs.create_dir_all(parent)?;
            }
        }
        Err(error) => return Err(error),
    }
    if kind == FileKind::Symlink {
        let target = String::from_utf8_lossy(bytes);
        let target = if cfg!(windows) {
            PathBuf::from(target.replace('/', "\\"))
        } else {
            PathBuf::from(target.into_owned())
        };
        match fs.symlink(&target, path) {
            Ok(()) => return Ok(()),
            // A system that refuses links to this user: the target, as a file.
            Err(error) if cfg!(windows) && error.raw_os_error() == Some(1314) => {}
            Err(error) => return Err(error),
        }
    }
    let file = fs.open(path, &OpenOptions::create_new())?;
    file.write_all_at(bytes, 0)?;
    drop(file);
    if kind == FileKind::Executable {
        fs.set_executable(path, true)?;
    }
    Ok(())
}

/// Removes the file at `path`, if it is there, then each directory above it that is left
/// empty, up to `top`.
fn remove<F: Fs>(fs: &F, top: &Path, path: &Path) -> io::Result<()> {
    match fs.metadata(path) {
        Ok(found) if found.kind == EntryKind::Dir => remove_all(fs, path)?,
        Ok(_) => fs.remove_file(path)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    let mut dir = path.parent();
    while let Some(here) = dir {
        if here == top || !here.starts_with(top) {
            break;
        }
        if fs.remove_dir(here).is_err() {
            // Not empty: nothing above it is.
            break;
        }
        dir = here.parent();
    }
    Ok(())
}

/// Removes the directory at `path` and everything in it, never following a link.
fn remove_all<F: Fs>(fs: &F, path: &Path) -> io::Result<()> {
    for entry in fs.read_dir_with_metadata(path)? {
        let (name, found) = entry;
        let below = path.join(name);
        if found.kind == EntryKind::Dir {
            remove_all(fs, &below)?;
        } else {
            fs.remove_file(&below)?;
        }
    }
    fs.remove_dir(path)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::time::{Duration, SystemTime};

    use urd_env::sim::{SimBuilder, SimEnv};
    use urd_env::{DirEntry, LockKind, Metadata, RealEnv};

    use super::*;
    use crate::failure::{Code, Details};
    use crate::testing::{make, repository};

    /// Runs `test` as the one client of a simulation, and returns what it returned.
    fn in_sim<T, F, Fut>(test: F) -> T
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
        let result = Rc::clone(&out);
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

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The file system `fs`, but for the paths whose metadata it can't read, and the error
    /// of the system that each link's creation fails with, if one is set.
    #[derive(Clone)]
    struct Faulty<F> {
        fs: F,
        unreadable: Arc<Mutex<Vec<PathBuf>>>,
        link_error: Arc<Mutex<Option<i32>>>,
    }

    impl<F> Faulty<F> {
        fn new(fs: F) -> Self {
            Self {
                fs,
                unreadable: Arc::default(),
                link_error: Arc::default(),
            }
        }
    }

    impl<F: Fs> Fs for Faulty<F> {
        type File = F::File;
        type Lock = F::Lock;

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
            self.fs.sync_dir(path)
        }

        fn sync_fs(&self, path: &Path) -> io::Result<()> {
            self.fs.sync_fs(path)
        }

        fn metadata(&self, path: &Path) -> io::Result<Metadata> {
            if lock(&self.unreadable).iter().any(|at| at == path) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "refused on purpose",
                ));
            }
            self.fs.metadata(path)
        }

        fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
            self.fs.read_link(path)
        }

        fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
            match *lock(&self.link_error) {
                Some(code) => Err(io::Error::from_raw_os_error(code)),
                None => self.fs.symlink(target, link),
            }
        }

        fn set_executable(&self, path: &Path, executable: bool) -> io::Result<()> {
            self.fs.set_executable(path, executable)
        }

        fn try_lock(&self, path: &Path, kind: LockKind) -> io::Result<Option<Self::Lock>> {
            self.fs.try_lock(path, kind)
        }
    }

    /// The world `env`, counting the pieces of blocking work it is given.
    #[derive(Clone)]
    struct Counting<E> {
        env: E,
        blocking: Arc<AtomicUsize>,
    }

    impl<E: Env> Env for Counting<E> {
        type Fs = E::Fs;
        type Net = E::Net;

        fn now(&self) -> SystemTime {
            self.env.now()
        }

        fn fill_random(&self, buf: &mut [u8]) -> io::Result<()> {
            self.env.fill_random(buf)
        }

        fn fs(&self) -> &Self::Fs {
            self.env.fs()
        }

        fn net(&self) -> &Self::Net {
            self.env.net()
        }

        fn boot(&self) -> io::Result<urd_env::Boot> {
            self.env.boot()
        }

        fn blocking<T, F>(&self, work: F) -> impl Future<Output = T> + Send
        where
            F: FnOnce() -> T + Send + 'static,
            T: Send + 'static,
        {
            self.blocking.fetch_add(1, Ordering::SeqCst);
            self.env.blocking(work)
        }
    }

    /// The top of the working copies of the tests.
    fn top() -> PathBuf {
        Path::new("/").join("w")
    }

    /// Writes `bytes` at `path`, making its directories.
    fn put<F: Fs>(fs: &F, path: &Path, bytes: &[u8]) {
        fs.create_dir_all(path.parent().unwrap()).unwrap();
        let file = fs.open(path, &OpenOptions::create_new()).unwrap();
        file.write_all_at(bytes, 0).unwrap();
    }

    /// What the file at `path` holds; `None` if there is no file there.
    fn held<F: Fs>(fs: &F, path: &Path) -> Option<Vec<u8>> {
        match fs.metadata(path) {
            Ok(found) if found.kind == EntryKind::File => {}
            _ => return None,
        }
        let file = fs.open(path, &OpenOptions::read_only()).unwrap();
        let mut bytes = vec![0; usize::try_from(file.len().unwrap()).unwrap()];
        file.read_exact_at(&mut bytes, 0).unwrap();
        Some(bytes)
    }

    fn there<F: Fs>(fs: &F, path: &Path) -> bool {
        fs.metadata(path).is_ok()
    }

    #[test]
    fn a_file_is_written_whole_in_place_of_what_was_there() {
        in_sim(|env| async move {
            let (fs, top) = (env.fs(), top());
            // Over a directory and all it holds.
            put(fs, &top.join("d").join("e").join("f"), b"deep");
            put(fs, &top.join("d").join("g"), b"g");
            write(fs, &top.join("d"), FileKind::Regular, b"was a directory").unwrap();
            assert_eq!(held(fs, &top.join("d")).unwrap(), b"was a directory");
            // Over a longer file.
            put(fs, &top.join("f"), b"a longer file than the one written");
            write(fs, &top.join("f"), FileKind::Regular, b"short").unwrap();
            assert_eq!(held(fs, &top.join("f")).unwrap(), b"short");
            // Where its directories are missing.
            let deep = top.join("a").join("b").join("c");
            write(fs, &deep, FileKind::Executable, b"#!/bin/sh\n").unwrap();
            assert_eq!(held(fs, &deep).unwrap(), b"#!/bin/sh\n");
            assert_eq!(fs.metadata(&deep).unwrap().executable, Some(true));
            // A link, with the system's separators.
            let link = top.join("a").join("link");
            write(fs, &link, FileKind::Symlink, b"b/c").unwrap();
            let target = if cfg!(windows) { "b\\c" } else { "b/c" };
            assert_eq!(fs.read_link(&link).unwrap(), Path::new(target));
        });
    }

    #[test]
    fn what_is_there_must_be_known_before_it_is_replaced_or_removed() {
        in_sim(|env| async move {
            let (fs, top) = (Faulty::new(env.fs().clone()), top());
            let path = top.join("d").join("f");
            lock(&fs.unreadable).push(path.clone());
            for written in [
                write(&fs, &path, FileKind::Regular, b"x"),
                remove(&fs, &top, &path),
            ] {
                let error = written.unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
                assert_eq!(error.to_string(), "refused on purpose");
            }
            assert!(!there(&fs, &top.join("d")));
        });
    }

    #[test]
    fn a_link_the_system_refuses_is_written_as_a_file_on_windows_alone() {
        in_sim(|env| async move {
            let (fs, top) = (Faulty::new(env.fs().clone()), top());
            // Error 1314 of Windows: the user lacks the privilege to make links.
            *lock(&fs.link_error) = Some(1314);
            let link = top.join("link");
            let written = write(&fs, &link, FileKind::Symlink, b"dir/target");
            if cfg!(windows) {
                written.unwrap();
                assert_eq!(held(&fs, &link).unwrap(), b"dir/target");
            } else {
                assert_eq!(written.unwrap_err().raw_os_error(), Some(1314));
                assert!(!there(&fs, &link));
            }
            *lock(&fs.link_error) = Some(5);
            let link = top.join("other");
            let written = write(&fs, &link, FileKind::Symlink, b"dir/target");
            assert_eq!(written.unwrap_err().raw_os_error(), Some(5));
            assert!(!there(&fs, &link));
        });
    }

    #[test]
    fn a_file_removed_takes_the_directories_it_leaves_empty_up_to_the_top() {
        in_sim(|env| async move {
            let (fs, top) = (env.fs(), top());
            let (a, b) = (top.join("a"), top.join("a").join("b"));
            put(fs, &b.join("c").join("f"), b"f");
            put(fs, &b.join("kept"), b"kept");
            remove(fs, &top, &b.join("c").join("f")).unwrap();
            assert!(!there(fs, &b.join("c")));
            assert_eq!(held(fs, &b.join("kept")).unwrap(), b"kept");

            // A directory, whole.
            put(fs, &a.join("d").join("e").join("f"), b"f");
            remove(fs, &top, &a.join("d")).unwrap();
            assert!(!there(fs, &a.join("d")));
            assert!(there(fs, &b));

            // A file that is not there.
            remove(fs, &top, &top.join("missing").join("f")).unwrap();

            // The top stays, emptied.
            remove(fs, &top, &b.join("kept")).unwrap();
            assert!(!there(fs, &a));
            assert_eq!(fs.read_dir(&top).unwrap().len(), 0);
        });
    }

    #[test]
    fn the_steps_made_are_counted() {
        in_sim(|env| async move {
            let (fs, top) = (env.fs(), top());
            put(fs, &top.join("old"), b"old");
            let steps = vec![
                Step::Write {
                    path: top.join("a"),
                    kind: FileKind::Regular,
                    bytes: b"a".to_vec(),
                },
                Step::Remove {
                    path: top.join("old"),
                },
                Step::Write {
                    path: top.join("b"),
                    kind: FileKind::Regular,
                    bytes: b"b".to_vec(),
                },
            ];
            let moved = apply(fs, &top, steps).unwrap();
            assert_eq!(
                moved,
                Moved {
                    written: 2,
                    removed: 1
                }
            );
            assert!(!there(fs, &top.join("old")));
        });
    }

    #[test]
    fn the_files_are_written_and_removed_in_batches() {
        in_sim(|env| async move {
            let env = Counting {
                env,
                blocking: Arc::default(),
            };
            let (engine, objects) = repository().await;
            let files: Vec<String> = (0..BATCH + 44).map(|n| format!("f{n:04}")).collect();
            let written: Vec<(&str, &[u8])> = files
                .iter()
                .map(|name| (name.as_str(), name.as_bytes()))
                .collect();
            let made = make(&engine, &[], &written).await;
            let root = engine.root_tree(made).await.unwrap();
            let location = Location::of_top(top());
            let trees = || StoreTrees(StoreFetch::new(&objects));

            let moved = materialize(&env, &engine, trees(), &location, None, Some(root))
                .await
                .unwrap();
            assert_eq!(
                moved,
                Moved {
                    written: files.len() as u64,
                    removed: 0
                }
            );
            assert_eq!(env.blocking.swap(0, Ordering::SeqCst), 2);
            for name in &files {
                assert_eq!(held(env.fs(), &top().join(name)).unwrap(), name.as_bytes());
            }

            let moved = materialize(&env, &engine, trees(), &location, Some(root), None)
                .await
                .unwrap();
            assert_eq!(
                moved,
                Moved {
                    written: 0,
                    removed: files.len() as u64
                }
            );
            assert_eq!(env.blocking.load(Ordering::SeqCst), 2);
            assert_eq!(env.fs().read_dir(&top()).unwrap().len(), 0);
        });
    }

    /// A store that holds no object.
    struct Empty;

    impl Fetch for Empty {
        type Error = Error;

        fn fetch(
            &mut self,
            _: Hash,
        ) -> impl Future<Output = Result<Option<Vec<u8>>, Error>> + Send {
            std::future::ready(Ok(None))
        }
    }

    #[tokio::test]
    async fn a_tree_missing_from_the_store_is_a_damaged_repository() {
        let (engine, _) = repository().await;
        let root = TreeId::from_hash(Hash::from_bytes([7; Hash::LEN]));
        let location = Location::of_top(top());
        let expected = tree::diff_files_async(None, Some(root), Empty)
            .next()
            .await
            .unwrap()
            .unwrap_err();
        assert!(!matches!(expected, DiffError::Fetch(_)), "{expected:?}");
        let failure = materialize(&RealEnv::new(), &engine, Empty, &location, None, Some(root))
            .await
            .unwrap_err();
        assert_eq!(failure.code, Code::DamagedRepository);
        assert_eq!(
            failure.message,
            format!("the repository is damaged: {expected}")
        );
        assert!(
            matches!(&*failure.details, Details::DamagedRepository { path } if *path == crate::repo::store_dir(&location)),
            "{failure:?}"
        );
    }
}
