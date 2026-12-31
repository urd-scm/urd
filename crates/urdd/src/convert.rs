//! The conversion of a data folder whose repositories are named by their directories to one
//! whose repositories have ids (see [`crate::registry`]): the first start of a server of
//! this version, or of a command that holds the folder's lock, does it, once.
//!
//! Before ids, a repository lived in `repos/<name>/`, a directory per component of its
//! name, and a directory of `repos/` was a repository if it held `store/format`. Each such
//! repository, in turn:
//!
//! 1. gets its record, written whole in its directory: a new id, its name, private, made by
//!    no one, at a time unknown (0);
//! 2. moves to `repos/<id>/`, and both directories of the move are synced.
//!
//! Then the directories of names left empty are removed, and `repos/` synced.
//!
//! A cut after 1 leaves a repository by name with its record: the next conversion moves it
//! under the id of its record. A cut after 2 leaves directories of names empty, which the
//! next removes. So each repository is in the old layout or in the new one, never lost nor
//! made twice; a conversion cut short is finished by the next start, and one with nothing
//! to convert changes nothing. Each repository converted is logged once, with its id.
//!
//! A `.urd` that linked to a repository's stores by its old directory must link to the new
//! one. The users' files, which named repositories, are converted after it, by the start
//! ([`crate::folder::prepare`]).

use std::path::{Path, PathBuf};

use urd_env::{EntryKind, Env, Fs};

use crate::FolderError;
use crate::folder::{REPOS_DIR, io_at, is_repo, write_file};
use crate::names::RepoName;
use crate::registry::{RECORD_FILE, Record, RepoId, exists, read_record_at};

/// Converts the repositories by name of the data folder `dir` to repositories by id: see
/// the [module documentation](self). Gives how many it converted.
///
/// # Errors
///
/// [`FolderError::Io`] if the disk fails, or `env` has no randomness to give;
/// [`FolderError::Invalid`] for a record that does not read.
pub(crate) fn convert<E: Env>(env: &E, dir: &Path) -> Result<usize, FolderError> {
    let (fs, repos) = (env.fs(), dir.join(REPOS_DIR));
    let Walked { found, names } = by_name(fs, &repos)?;
    for (name, at) in &found {
        let id = convert_one(env, &repos, name, at)?;
        tracing::info!(repo = name.as_str(), id = %id, "converted the repository to its id");
    }
    if names.is_empty() {
        return Ok(found.len());
    }
    // Deepest first: a directory of names is empty once those in it are gone. One that
    // still holds something stays, and the error that says so is no failure.
    for at in names.iter().rev() {
        let _ = fs.remove_dir(at);
    }
    fs.sync_dir(&repos).map_err(io_at("sync", &repos))?;
    Ok(found.len())
}

/// Moves the repository `name`, in the directory `at` under `repos`, to `repos/<id>/`,
/// with a record of a new id, or of the one a conversion cut short wrote; gives its id.
fn convert_one<E: Env>(
    env: &E,
    repos: &Path,
    name: &RepoName,
    at: &Path,
) -> Result<RepoId, FolderError> {
    let fs = env.fs();
    let file = at.join(RECORD_FILE);
    let id = if exists(fs, &file)? {
        record_of(fs, at)?.id
    } else {
        let id = RepoId::draw(env).map_err(io_at("draw an id for", at))?;
        let record = Record {
            id,
            name: name.clone(),
            public: false,
            made_by: String::new(),
            made: 0,
        };
        write_file(fs, &file, record.to_toml().as_bytes())?;
        id
    };
    let target = repos.join(id.to_string());
    if exists(fs, &target)? {
        return Err(FolderError::Invalid {
            file,
            why: format!("its id is {id}, whose repository is there already"),
        });
    }
    fs.rename(at, &target).map_err(io_at("move", at))?;
    for synced in [Some(repos), at.parent()].into_iter().flatten() {
        fs.sync_dir(synced).map_err(io_at("sync", synced))?;
    }
    Ok(id)
}

/// The record in the directory `at`.
fn record_of<F: Fs>(fs: &F, at: &Path) -> Result<Record, FolderError> {
    read_record_at(fs, &at.join(RECORD_FILE))
}

/// What a walk of a folder by name finds.
struct Walked {
    /// The repositories, each with its directory, in the order of their names.
    found: Vec<(RepoName, PathBuf)>,
    /// The directories of names, each after the one it is in.
    names: Vec<PathBuf>,
}

/// The repositories by name under `repos`, and the directories of their names.
fn by_name<F: Fs>(fs: &F, repos: &Path) -> Result<Walked, FolderError> {
    let (mut found, mut names) = (Vec::new(), Vec::new());
    let mut dirs = vec![(repos.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = dirs.pop() {
        let entries = match fs.read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io_at("list", &dir)(error)),
        };
        for entry in entries {
            // A name that is no component of a name is no repository's: skipped.
            let Some(component) = entry.name.to_str().filter(|_| entry.kind == EntryKind::Dir)
            else {
                continue;
            };
            let at = dir.join(component);
            if prefix.is_empty() && is_by_id(fs, &at, component)? {
                continue;
            }
            let name = if prefix.is_empty() {
                component.to_owned()
            } else {
                format!("{prefix}/{component}")
            };
            let held = exists(fs, &at.join(RECORD_FILE))?
                || is_repo(fs, &at).map_err(io_at("look at", &at))?;
            match RepoName::new(name.as_str()) {
                Ok(repo) if held => found.push((repo, at)),
                _ if !held && RepoName::new(format!("{name}/x")).is_ok() => {
                    names.push(at.clone());
                    dirs.push((at, name));
                }
                _ => {}
            }
        }
    }
    found.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(Walked { found, names })
}

/// Whether the directory `at` of `repos/`, named `component`, is a repository by id: its
/// name is the id of its record.
fn is_by_id<F: Fs>(fs: &F, at: &Path, component: &str) -> Result<bool, FolderError> {
    let Ok(id) = component.parse::<RepoId>() else {
        return Ok(false);
    };
    if !exists(fs, &at.join(RECORD_FILE))? {
        return Ok(false);
    }
    Ok(record_of(fs, at)?.id == id)
}
