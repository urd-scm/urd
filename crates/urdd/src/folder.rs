//! The data folder: the configuration, the repositories, and what tells a server is there.
//!
//! | Name | What it is |
//! |---|---|
//! | `urdd.toml` | the configuration (see [`crate::config`]); a folder without it is none |
//! | `root.key` | the server's private key, which signs its tokens: readable by its owner alone |
//! | `revoked` | the ids of revoked tokens, one per line: read at the start, and again on SIGHUP |
//! | `lock` | the folder's lock: a server holds it alone for as long as it serves the folder, and a command that makes a repository without a server holds it while it does |
//! | `serving` | the addresses of the server that holds the folder, for the commands that ask it to make or list repositories |
//! | `tmp/` | repositories being made, moved into `repos/` once whole |
//! | `repos/` | the repositories: `repos/<name>/`, a directory per component of the name |
//!
//! **A repository** `repos/<name>/` is laid out as the `.urd` directory of a local
//! repository, without a working copy: its stores in `store/`, the directory `urd-local`
//! owns, with the engine's state in them. So a local command reaches it through a `.urd`
//! that links to it, and the lock of `store/` keeps a local command and a server from
//! holding it at once. A server that holds it open also holds the lock of the empty file
//! `served`, which a local command refused by the lock looks at to say why.
//!
//! **Whoever reads `root.key` makes tokens the server takes**: `urdd token mint` reads it,
//! with no server, and so do the commands that ask a server to make or list repositories.
//! A server keeps only its public half.
//!
//! **A repository is made whole, then moved into place.** Its stores and the engine's state
//! are made in `tmp/`, each step durable, then the directory is renamed into `repos/`, whose
//! entry is made durable. A crash leaves either no repository, which making it again
//! finishes from what `tmp/` holds, or a whole one: never a half-made repository in
//! `repos/`. A directory of `repos/` is a repository if it holds `store/format`; no name
//! being the directory of another, that tells repositories from the directories of names.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use urd_auth::{Revoked, RootKey};
use urd_engine::{Engine, OpenError as EngineOpenError};
use urd_env::{EntryKind, Env, File as _, Fs, LockKind, LockOf, OpenOptions};
use urd_local::{FORMAT_FILE, Local, OpenError as LocalOpenError, Options};

use crate::config::{self, Config, ConfigError};
use crate::names::{RepoName, dir_of};

/// The directory of the repositories.
pub const REPOS_DIR: &str = "repos";

/// The directory of the repositories being made.
pub const TMP_DIR: &str = "tmp";

/// The folder's lock file.
pub const LOCK_FILE: &str = "lock";

/// The file of the server's private key.
pub const KEY_FILE: &str = "root.key";

/// The file of the ids of revoked tokens.
pub const REVOKED_FILE: &str = "revoked";

/// The most bytes read of the key's file, or of the list of revoked tokens.
const MAX_LIST_LEN: u64 = 1 << 20;

/// What a new list of revoked tokens holds: how to write it.
const REVOKED_HEADER: &str = "# Revoked tokens: the id of a token per line, in hexadecimal, as `urdd token \
                              mint` prints it.\n\
                              # A server reads this file at its start, and again on SIGHUP. \
                              The id of a token revokes every token narrowed from it.\n";

/// The file in which a server writes its addresses.
pub const SERVING_FILE: &str = "serving";

/// The directory of a repository's stores, in its directory: as in a local repository's
/// `.urd`.
pub const STORE_DIR: &str = "store";

/// The lock file a server holds in a repository's directory while it holds the repository
/// open.
pub const SERVED_FILE: &str = "served";

/// Why an operation on a data folder failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum FolderError {
    /// `urdd init` found a data folder there already.
    Exists {
        /// The folder.
        dir: PathBuf,
    },
    /// The directory holds no `urdd.toml`.
    NotAFolder {
        /// The directory.
        dir: PathBuf,
    },
    /// The configuration is not valid.
    Config {
        /// The file.
        file: PathBuf,
        /// What is wrong.
        error: ConfigError,
    },
    /// A file of the folder does not read: the key, or the list of revoked tokens.
    Invalid {
        /// The file.
        file: PathBuf,
        /// What is wrong with it.
        why: String,
    },
    /// Another server, or a command, holds the folder's lock.
    Busy {
        /// The lock file.
        lock: PathBuf,
    },
    /// The disk failed.
    Io {
        /// What was being done.
        doing: &'static str,
        /// The path it was done to.
        path: PathBuf,
        /// The error.
        error: io::Error,
    },
}

impl fmt::Display for FolderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exists { dir } => write!(f, "{} is a data folder already", dir.display()),
            Self::NotAFolder { dir } => write!(
                f,
                "{} is not a data folder: it holds no {}",
                dir.display(),
                config::FILE_NAME
            ),
            Self::Config { file, error } => write!(f, "{}: {error}", file.display()),
            Self::Invalid { file, why } => write!(f, "{}: {why}", file.display()),
            Self::Busy { lock } => write!(
                f,
                "another server, or a command, holds the data folder's lock, {}",
                lock.display()
            ),
            Self::Io { doing, path, error } => {
                write!(f, "can't {doing} {}: {error}", path.display())
            }
        }
    }
}

impl std::error::Error for FolderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config { error, .. } => Some(error),
            Self::Io { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// A closure that makes the [`FolderError::Io`] of `doing` to `path`.
pub(crate) fn io_at(doing: &'static str, path: &Path) -> impl FnOnce(io::Error) -> FolderError {
    let path = path.to_path_buf();
    move |error| FolderError::Io { doing, path, error }
}

/// Why a repository could not be made.
#[derive(Debug)]
#[non_exhaustive]
pub enum CreateError {
    /// A repository of that name is there.
    Exists {
        /// The name.
        name: String,
    },
    /// The name is that of a directory of other repositories' names, or a repository's
    /// name is a directory of it.
    Clash {
        /// The name.
        name: String,
        /// The repository, or the directory of repositories, in the way.
        other: String,
    },
    /// The disk or a store failed.
    Failed {
        /// What failed.
        why: String,
    },
}

impl fmt::Display for CreateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exists { name } => write!(f, "a repository named {name:?} is there already"),
            Self::Clash { name, other } if other == name => write!(
                f,
                "{name:?} is a directory of other repositories' names: no name is the \
                 directory of another"
            ),
            Self::Clash { name, other } => write!(
                f,
                "{other:?} is a repository: no name is the directory of another, so there \
                 can't be one named {name:?}"
            ),
            Self::Failed { why } => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for CreateError {}

/// Makes a data folder in `dir`, which is made if missing, with its parents: its
/// configuration `config`, a new private key drawn from the randomness of `env`, an empty
/// list of revoked tokens, and the directories of its repositories. Each step is durable
/// before the next, the configuration last: a making cut short is made again, with another
/// key, no token having been made with the first.
///
/// # Errors
///
/// [`FolderError::Exists`] if `dir` holds a configuration already; [`FolderError::Io`] if
/// the disk fails, or `env` has no randomness to give.
pub async fn init<E: Env>(env: &E, dir: &Path, config: &Config) -> Result<(), FolderError> {
    let key = RootKey::generate(env).map_err(io_at("draw a key for", &dir.join(KEY_FILE)))?;
    let (fs, dir, text) = (env.fs().clone(), dir.to_path_buf(), config.to_toml());
    env.blocking(move || {
        let file = dir.join(config::FILE_NAME);
        match fs.metadata(&file) {
            Ok(_) => return Err(FolderError::Exists { dir }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_at("look at", &file)(error)),
        }
        make_dirs(&fs, &dir)?;
        for name in [REPOS_DIR, TMP_DIR] {
            make_dirs(&fs, &dir.join(name))?;
        }
        let mut secret = key.to_text();
        secret.push('\n');
        write_whole(&fs, &dir.join(KEY_FILE), secret.as_bytes(), true)?;
        write_file(&fs, &dir.join(REVOKED_FILE), REVOKED_HEADER.as_bytes())?;
        write_file(&fs, &file, text.as_bytes())
    })
    .await
}

/// The private key of the data folder `dir`.
///
/// # Errors
///
/// [`FolderError::Io`] if it can't be read, or is missing; [`FolderError::Invalid`] if it
/// does not read.
pub async fn read_key<E: Env>(env: &E, dir: &Path) -> Result<RootKey, FolderError> {
    let file = dir.join(KEY_FILE);
    let text = read_text(env, &file)
        .await?
        .ok_or_else(|| FolderError::Io {
            doing: "read",
            path: file.clone(),
            error: io::Error::new(
                io::ErrorKind::NotFound,
                "the folder has no key: it was made before servers had keys, or the key was lost",
            ),
        })?;
    RootKey::from_text(&text).map_err(|error| FolderError::Invalid {
        file,
        why: error.to_string(),
    })
}

/// The list of revoked tokens of the data folder `dir`: none if it has no list.
///
/// # Errors
///
/// [`FolderError::Io`] if it can't be read; [`FolderError::Invalid`] if a line is not an
/// id.
pub async fn read_revoked<E: Env>(env: &E, dir: &Path) -> Result<Revoked, FolderError> {
    let file = dir.join(REVOKED_FILE);
    let Some(text) = read_text(env, &file).await? else {
        return Ok(Revoked::none());
    };
    Revoked::parse(&text).map_err(|error| FolderError::Invalid {
        file,
        why: error.to_string(),
    })
}

/// The text of the file `file` of a data folder, of at most [`MAX_LIST_LEN`] bytes; `None`
/// if it is missing.
async fn read_text<E: Env>(env: &E, file: &Path) -> Result<Option<String>, FolderError> {
    let (fs, at) = (env.fs().clone(), file.to_path_buf());
    let Some(bytes) = env
        .blocking(move || read_file(&fs, &at, MAX_LIST_LEN))
        .await
        .map_err(io_at("read", file))?
    else {
        return Ok(None);
    };
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| FolderError::Invalid {
            file: file.to_path_buf(),
            why: "it is not UTF-8 text".to_owned(),
        })
}

/// Makes `dir` and the parents it lacks, and makes each entry made durable in its parent.
pub(crate) fn make_dirs<F: Fs>(fs: &F, dir: &Path) -> Result<(), FolderError> {
    // The directories to sync: the parents of those made, from the nearest that was there.
    let mut synced = Vec::new();
    let mut here = Some(dir);
    while let Some(at) = here {
        match fs.metadata(at) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(parent) = at.parent() {
                    synced.push(parent.to_path_buf());
                }
                here = at.parent();
            }
            Err(error) => return Err(io_at("look at", at)(error)),
        }
    }
    fs.create_dir_all(dir).map_err(io_at("make", dir))?;
    for parent in synced.iter().rev() {
        // The parent of a relative path may be empty: the working directory, synced by
        // none.
        if parent.as_os_str().is_empty() {
            continue;
        }
        fs.sync_dir(parent).map_err(io_at("sync", parent))?;
    }
    Ok(())
}

/// Writes `bytes` as the file `path`, whole or not at all: to a draft beside it, synced,
/// renamed over it, and the directory synced.
fn write_file<F: Fs>(fs: &F, path: &Path, bytes: &[u8]) -> Result<(), FolderError> {
    write_whole(fs, path, bytes, false)
}

/// As [`write_file`]; if `private`, the draft is made new, readable by its owner alone,
/// before a byte is written in it, a draft left by a write cut short removed first.
pub(crate) fn write_whole<F: Fs>(
    fs: &F,
    path: &Path,
    bytes: &[u8],
    private: bool,
) -> Result<(), FolderError> {
    let mut draft = path.as_os_str().to_owned();
    draft.push(".new");
    let draft = PathBuf::from(draft);
    let options = if private {
        match fs.remove_file(&draft) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_at("remove", &draft)(error)),
        }
        OpenOptions {
            private: true,
            ..OpenOptions::create_new()
        }
    } else {
        OpenOptions {
            truncate: true,
            ..OpenOptions::create()
        }
    };
    let file = fs.open(&draft, &options).map_err(io_at("write", &draft))?;
    file.write_all_at(bytes, 0)
        .and_then(|()| file.sync_data())
        .map_err(io_at("write", &draft))?;
    drop(file);
    fs.rename(&draft, path).map_err(io_at("write", path))?;
    let parent = path.parent().unwrap_or(Path::new(""));
    if !parent.as_os_str().is_empty() {
        fs.sync_dir(parent).map_err(io_at("sync", parent))?;
    }
    Ok(())
}

/// Reads the file `path`, of at most `max` bytes; `None` if it is missing.
pub(crate) fn read_file<F: Fs>(fs: &F, path: &Path, max: u64) -> io::Result<Option<Vec<u8>>> {
    let file = match fs.open(path, &OpenOptions::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let len = file.len()?;
    if len > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{len} bytes, more than the {max} read"),
        ));
    }
    let mut bytes = vec![0; usize::try_from(len).unwrap_or(usize::MAX)];
    file.read_exact_at(&mut bytes, 0)?;
    Ok(Some(bytes))
}

/// The configuration of the data folder `dir`.
///
/// # Errors
///
/// [`FolderError::NotAFolder`] if it has none, [`FolderError::Config`] if it is not valid,
/// [`FolderError::Io`] if it can't be read.
pub async fn read_config<E: Env>(env: &E, dir: &Path) -> Result<Config, FolderError> {
    let (fs, file) = (env.fs().clone(), dir.join(config::FILE_NAME));
    let at = file.clone();
    let bytes = env
        .blocking(move || read_file(&fs, &at, config::MAX_FILE_LEN))
        .await
        .map_err(io_at("read", &file))?
        .ok_or_else(|| FolderError::NotAFolder {
            dir: dir.to_path_buf(),
        })?;
    let text = std::str::from_utf8(&bytes).map_err(|_| FolderError::Config {
        file: file.clone(),
        error: ConfigError {
            key: None,
            why: "it is not UTF-8 text".to_owned(),
        },
    })?;
    Config::parse(text).map_err(|error| FolderError::Config { file, error })
}

/// Takes the lock of the data folder `dir` alone, trying once: `None` if another holds it.
///
/// # Errors
///
/// [`FolderError::NotAFolder`] if `dir` holds no configuration; [`FolderError::Io`] if
/// the disk fails.
pub async fn try_lock<E: Env>(env: &E, dir: &Path) -> Result<Option<LockOf<E>>, FolderError> {
    let (fs, dir) = (env.fs().clone(), dir.to_path_buf());
    env.blocking(move || {
        let file = dir.join(config::FILE_NAME);
        match fs.metadata(&file) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(FolderError::NotAFolder { dir });
            }
            Err(error) => return Err(io_at("look at", &file)(error)),
        }
        let lock = dir.join(LOCK_FILE);
        fs.try_lock(&lock, LockKind::Exclusive)
            .map_err(io_at("lock", &lock))
    })
    .await
}

/// Writes the addresses of the server that holds the data folder `dir`: its repositories
/// at `listen`, its admin service at `admin`.
///
/// # Errors
///
/// [`FolderError::Io`] if the disk fails.
pub async fn write_serving<E: Env>(
    env: &E,
    dir: &Path,
    listen: &str,
    admin: &str,
) -> Result<(), FolderError> {
    let (fs, file) = (env.fs().clone(), dir.join(SERVING_FILE));
    let text = format!(
        "# The server that holds this folder: written at its start, removed at its stop.\n\
         listen = \"{listen}\"\nadmin = \"{admin}\"\n"
    );
    env.blocking(move || write_file(&fs, &file, text.as_bytes()))
        .await
}

/// Removes what [`write_serving`] wrote, if it is there.
pub(crate) async fn remove_serving<E: Env>(env: &E, dir: &Path) {
    let (fs, file) = (env.fs().clone(), dir.join(SERVING_FILE));
    // Only a help to the commands, which check the folder's lock first.
    let _ = env.blocking(move || fs.remove_file(&file)).await;
}

/// The address of the admin service of the server that holds the data folder `dir`, as it
/// wrote it; `None` if it wrote none.
///
/// # Errors
///
/// [`FolderError::Io`] if the file can't be read; [`FolderError::Config`] if it does not
/// read.
pub async fn read_admin<E: Env>(env: &E, dir: &Path) -> Result<Option<String>, FolderError> {
    let (fs, file) = (env.fs().clone(), dir.join(SERVING_FILE));
    let at = file.clone();
    let Some(bytes) = env
        .blocking(move || read_file(&fs, &at, config::MAX_FILE_LEN))
        .await
        .map_err(io_at("read", &file))?
    else {
        return Ok(None);
    };
    let unreadable = |why: &str| FolderError::Config {
        file: file.clone(),
        error: ConfigError {
            key: Some("admin".to_owned()),
            why: why.to_owned(),
        },
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| unreadable("not UTF-8 text"))?;
    let table = toml::de::DeTable::parse(text).map_err(|_| unreadable("not TOML"))?;
    let admin = table
        .get_ref()
        .iter()
        .find(|(key, _)| *key.get_ref() == "admin")
        .and_then(|(_, value)| match value.get_ref() {
            toml::de::DeValue::String(admin) => Some(admin.to_string()),
            _ => None,
        });
    admin.map(Some).ok_or_else(|| unreadable("missing"))
}

/// Whether the directory `dir` is a repository: whether it holds `store/format`.
fn is_repo<F: Fs>(fs: &F, dir: &Path) -> io::Result<bool> {
    match fs.metadata(&dir.join(STORE_DIR).join(FORMAT_FILE)) {
        Ok(found) => Ok(found.kind == EntryKind::File),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// The directory of the repository `name` in the data folder `dir`.
pub fn repo_dir(dir: &Path, name: &RepoName) -> PathBuf {
    name.dir_in(&dir.join(REPOS_DIR))
}

/// Whether the data folder `dir` holds the repository `name`.
///
/// # Errors
///
/// If the disk fails.
pub async fn holds<E: Env>(env: &E, dir: &Path, name: &RepoName) -> io::Result<bool> {
    let (fs, at) = (env.fs().clone(), repo_dir(dir, name));
    env.blocking(move || is_repo(&fs, &at)).await
}

/// Makes the repository `name` in the data folder `dir`: see the [module
/// documentation](self). The caller makes sure that nothing else makes repositories in the
/// folder meanwhile: a server makes them one at a time, and a command holds the folder's
/// lock.
///
/// # Errors
///
/// [`CreateError::Exists`] if it is there; [`CreateError::Clash`] if the name is a
/// directory of other names, or below a repository's; [`CreateError::Failed`] if the disk
/// or a store fails.
pub async fn create<E: Env>(env: &E, dir: &Path, name: &RepoName) -> Result<(), CreateError> {
    let failed = |why: String| CreateError::Failed { why };
    let repos = dir.join(REPOS_DIR);
    let target = name.dir_in(&repos);
    let (fs, at, wanted) = (env.fs().clone(), repos.clone(), name.clone());
    env.blocking(move || check_free(&fs, &at, &wanted)).await?;
    // Made where no server looks, named after the name, so that a making cut short is
    // finished by the next one.
    let tmp = dir.join(TMP_DIR).join(name.as_str().replace('/', "%"));
    let (fs, at) = (env.fs().clone(), tmp.clone());
    env.blocking(move || make_dirs(&fs, &at))
        .await
        .map_err(|error| failed(error.to_string()))?;
    let store = tmp.join(STORE_DIR);
    let local = match Local::init(env.clone(), &store, Options::default()).await {
        Ok(local) => local,
        Err(LocalOpenError::Exists { .. }) => Local::open(env.clone(), &store, Options::default())
            .await
            .map_err(|error| failed(error.to_string()))?,
        Err(error) => return Err(failed(error.to_string())),
    };
    let meta = local.meta().clone();
    let made = Engine::init(env.clone(), local.clone(), meta).await;
    let closed = local.close().await;
    made.map_err(|error: EngineOpenError| failed(error.to_string()))?;
    closed.map_err(|error| failed(error.to_string()))?;
    let fs = env.fs().clone();
    env.blocking(move || -> Result<(), FolderError> {
        if let Some(parent) = target.parent() {
            make_dirs(&fs, parent)?;
        }
        fs.rename(&tmp, &target).map_err(io_at("move", &tmp))?;
        let parent = target.parent().unwrap_or(&repos);
        fs.sync_dir(parent).map_err(io_at("sync", parent))?;
        let tmp_dir = tmp.parent().unwrap_or(&tmp);
        fs.sync_dir(tmp_dir).map_err(io_at("sync", tmp_dir))
    })
    .await
    .map_err(|error| failed(error.to_string()))
}

/// Checks that the repository `name` can be made under `repos`: no repository is a
/// directory of it, and nothing is at its place.
fn check_free<F: Fs>(fs: &F, repos: &Path, name: &RepoName) -> Result<(), CreateError> {
    let failed = |error: io::Error| CreateError::Failed {
        why: format!("can't look at {}: {error}", repos.display()),
    };
    for above in name.dirs() {
        if is_repo(fs, &dir_of(repos, above)).map_err(failed)? {
            return Err(CreateError::Clash {
                name: name.as_str().to_owned(),
                other: above.to_owned(),
            });
        }
    }
    let target = name.dir_in(repos);
    match fs.metadata(&target) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(failed(error)),
        Ok(_) if is_repo(fs, &target).map_err(failed)? => Err(CreateError::Exists {
            name: name.as_str().to_owned(),
        }),
        Ok(_) => Err(CreateError::Clash {
            name: name.as_str().to_owned(),
            other: name.as_str().to_owned(),
        }),
    }
}

/// The names of the repositories of the data folder `dir` after `after`, in the order of
/// their bytes, at most `limit` of them; and whether there are more.
///
/// # Errors
///
/// If the disk fails.
pub async fn list<E: Env>(
    env: &E,
    dir: &Path,
    after: Option<&str>,
    limit: usize,
) -> io::Result<(Vec<String>, bool)> {
    let (fs, repos) = (env.fs().clone(), dir.join(REPOS_DIR));
    let mut names = env.blocking(move || walk(&fs, &repos)).await?;
    names.sort_unstable();
    let start = after.map_or(0, |after| {
        names.partition_point(|name| name.as_str() <= after)
    });
    let page: Vec<String> = names.drain(start..).take(limit.saturating_add(1)).collect();
    let more = page.len() > limit;
    Ok((page.into_iter().take(limit).collect(), more))
}

/// The names of every repository under `repos`.
fn walk<F: Fs>(fs: &F, repos: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    let mut dirs = vec![(repos.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = dirs.pop() {
        let entries = match fs.read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            if entry.kind != EntryKind::Dir {
                continue;
            }
            // A name that is no component of a name is no repository's: skipped.
            let Some(component) = entry.name.to_str() else {
                continue;
            };
            let name = if prefix.is_empty() {
                component.to_owned()
            } else {
                format!("{prefix}/{component}")
            };
            if RepoName::new(name.as_str()).is_err() && RepoName::new(format!("{name}/x")).is_err()
            {
                continue;
            }
            let at = dir.join(OsStr::new(component));
            if is_repo(fs, &at)? {
                if RepoName::new(name.as_str()).is_ok() {
                    names.push(name);
                }
            } else {
                dirs.push((at, name));
            }
        }
    }
    Ok(names)
}
