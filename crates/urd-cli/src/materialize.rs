//! The files of a working copy moved from one tree to another: what a clone and a sync do.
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

use crate::failure::Failure;
use crate::remote::Remote;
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

/// Moves the files of the working copy at `location` from the tree `before` to the tree
/// `after` (`None` for the tree of no file), reading both, and the contents, through
/// `remote`.
///
/// # Errors
///
/// `io` if the disk fails; the failures of the calls of `remote`.
pub async fn materialize<E: Env>(
    env: &E,
    remote: &Remote<E>,
    location: &Location,
    before: Option<TreeId>,
    after: Option<TreeId>,
) -> Result<Moved, Failure> {
    let mut moved = Moved::default();
    let mut diff = tree::diff_files_async(before, after, remote.trees());
    let mut steps = Vec::new();
    loop {
        let next = diff.next().await;
        let done = next.is_none();
        if let Some(item) = next {
            let (path, change) = item.map_err(|error| diff_failure(error, location))?;
            let at = on_disk(&location.top, &path);
            match change {
                Change::Added(file) | Change::Changed { after: file, .. } => {
                    let bytes = content(remote, &file, &path, location).await?;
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

/// The bytes of `file`, at `path`, read through `remote`.
async fn content<E: Env>(
    remote: &Remote<E>,
    file: &File,
    path: &RepoPath,
    location: &Location,
) -> Result<Vec<u8>, Failure> {
    match remote.read_content(file.content).await {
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
