//! The data folder: the configuration, the repositories, and what tells a server is there.
//!
//! | Name | What it is |
//! |---|---|
//! | `urdd.toml` | the configuration (see [`crate::config`]); a folder without it is none |
//! | `root.key` | the server's private key, which signs its tokens: readable by its owner alone |
//! | `revoked` | the ids of revoked tokens, one per line: read at the start, and again on SIGHUP |
//! | `node` | the server's node in the group of each of its repositories: a number not zero, in hexadecimal, drawn at random at the first start or making, never changed |
//! | `lock` | the folder's lock: a server holds it alone for as long as it serves the folder, and a command that makes a repository without a server holds it while it does |
//! | `serving` | the addresses of the server that holds the folder, for the commands that ask it to make or list repositories |
//! | `tmp/` | repositories being made, moved into `repos/` once whole, and being removed |
//! | `repos/` | the repositories: `repos/<id>/`, each with its record (see [`crate::registry`]) |
//! | `cluster/` | the server's node of a cluster: its certificate and key, and the authority's (see [`urd_ca::store`]); and its replica of the cluster's directory, made at its first start, a cluster of one for a server alone (see [`urd_raft::cluster`]) |
//! | `users/` | the users (see [`crate::users`]) |
//!
//! **A repository** `repos/<id>/` is laid out as the `.urd` directory of a local
//! repository, without a working copy: its stores in `store/`, the directory `urd-local`
//! owns, with the engine's state in them; beside them, its record `repo.toml`, which names
//! it. So a local command reaches it through a `.urd` that links to it, and the lock of
//! `store/` keeps a local command and a server from holding it at once. A server that
//! holds it open also holds the lock of the empty file `served`, which a local command
//! refused by the lock looks at to say why.
//!
//! **The metadata of a repository is the state of a group of one voter**, the server's
//! node: each transaction of it is an entry of the group's log, durable before it is
//! applied (see the crates `urd-raft` and `urd-local`). A repository is made as a group; one
//! made before groups is converted in place at its first opening, durably, which the log
//! says once; a later opening finds the group there and converts nothing.
//!
//! Its id never changes, and its name is a line of its record: a name is no directory, so
//! one name may be the start of another (`ada` and `ada/web`). A folder made before
//! repositories had ids, with a directory per component of each name, is converted at its
//! first start, in place, as [`prepare`] says.
//!
//! **Whoever reads `root.key` makes tokens the server takes**: `urdd token mint` reads it,
//! with no server, and so do the commands that ask a server to make or list repositories.
//! A server keeps only its public half.
//!
//! **A repository is made whole, then moved into place**, then made. Its stores and the
//! engine's state are made in `tmp/<id>/`, each step durable, with its record and the
//! marker `pending`; then the directory is renamed into `repos/`, whose entry is made
//! durable; then its first grants are written, and the marker removed (see
//! [`crate::making`]). A crash leaves either nothing in `repos/`, or a repository being
//! made, which the next start removes with its grants ([`prepare`]), or a whole one: never
//! a half-made repository that a call reaches.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use urd_auth::{Revoked, RootKey};
use urd_engine::{Engine, OpenError as EngineOpenError};
use urd_env::{EntryKind, Env, File as _, Fs, LockKind, LockOf, OpenOptions};
use urd_local::{FORMAT_FILE, Local, Options};

use crate::config::{self, Config, ConfigError};
use crate::names::RepoName;
use crate::registry::{PENDING_FILE, RECORD_FILE, Record, Registry, RepoId};
use crate::users;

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

/// The most bytes read of the file of the node.
const MAX_NODE_LEN: u64 = 64;

/// The most bytes read of the key's file, or of the list of revoked tokens.
const MAX_LIST_LEN: u64 = 1 << 20;

/// What a new list of revoked tokens holds: how to write it.
const REVOKED_HEADER: &str = "# Revoked tokens: the id of a token per line, in hexadecimal, as `urdd token \
                              mint` prints it.\n\
                              # A server reads this file at its start, and again on SIGHUP. \
                              The id of a token revokes every token narrowed from it.\n";

/// The file of the server's node in the groups of its repositories.
pub const NODE_FILE: &str = "node";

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
pub(crate) fn write_file<F: Fs>(fs: &F, path: &Path, bytes: &[u8]) -> Result<(), FolderError> {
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

/// The server's node in the groups of the repositories of the data folder `dir`: the number
/// its file `node` holds, in hexadecimal; if it has none, a number not zero drawn at random,
/// written first, durably, whole. The caller holds the folder's lock, so that two never
/// draw one each.
///
/// # Errors
///
/// [`FolderError::Invalid`] if the file holds no such number, [`FolderError::Io`] if the
/// disk fails.
pub async fn node<E: Env>(env: &E, dir: &Path) -> Result<u64, FolderError> {
    let (fs, file) = (env.fs().clone(), dir.join(NODE_FILE));
    let drawn = draw_node(env).map_err(io_at("draw the node of", &file))?;
    env.blocking(move || {
        let bytes = read_file(&fs, &file, MAX_NODE_LEN).map_err(io_at("read", &file))?;
        let Some(bytes) = bytes else {
            write_file(&fs, &file, format!("{drawn:x}\n").as_bytes())?;
            return Ok(drawn);
        };
        let invalid = || FolderError::Invalid {
            file: file.clone(),
            why: "not the number of a node, in hexadecimal".to_owned(),
        };
        let text = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
        match u64::from_str_radix(text.trim_end(), 16) {
            Ok(node) if node != 0 => Ok(node),
            _ => Err(invalid()),
        }
    })
    .await
}

/// Readies the data folder `dir`, with no repository, to join a cluster: removes the
/// directory of its own that a server alone made there, and draws the folder a new node,
/// written over its file `node`, durably, whole. A node that left a cluster never joins
/// again under its number: a join is always under a new one. Gives the new node; `None` if
/// the folder holds a repository, made or being made, or in the trash: a server with
/// repositories is the first node of its own cluster, and never joins another. The caller
/// holds the folder's lock.
///
/// A crash at any point leaves a folder with no repository, which a join readies again.
///
/// # Errors
///
/// [`FolderError::Io`] if the disk fails.
pub async fn ready_to_join<E: Env>(env: &E, dir: &Path) -> Result<Option<u64>, FolderError> {
    let fs = env.fs().clone();
    let (dir, drawn) = (
        dir.to_path_buf(),
        draw_node(env).map_err(io_at("draw the node of", dir))?,
    );
    env.blocking(move || {
        let repos = dir.join(REPOS_DIR);
        let held = match fs.read_dir(&repos) {
            Ok(entries) => !entries.is_empty(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(io_at("list", &repos)(error)),
        };
        if held {
            return Ok(None);
        }
        let cluster = dir.join(urd_ca::store::CLUSTER_DIR);
        for made in ["directory", "groups", "left"] {
            remove_all(&fs, &cluster.join(made))?;
        }
        write_file(&fs, &dir.join(NODE_FILE), format!("{drawn:x}\n").as_bytes())?;
        Ok(Some(drawn))
    })
    .await
}

/// A number not zero drawn at random, for a node.
fn draw_node<E: Env>(env: &E) -> io::Result<u64> {
    loop {
        let node = env.random_u64()?;
        if node != 0 {
            return Ok(node);
        }
    }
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
    write_serving_all(env, dir, (listen, admin), None).await
}

/// Writes in the data folder `dir` that a server serves it, as [`write_serving`] does, and
/// its cluster at `cluster` if it serves one.
///
/// # Errors
///
/// [`FolderError::Io`] if the disk fails.
pub async fn write_serving_all<E: Env>(
    env: &E,
    dir: &Path,
    (listen, admin): (&str, &str),
    cluster: Option<&str>,
) -> Result<(), FolderError> {
    let (fs, file) = (env.fs().clone(), dir.join(SERVING_FILE));
    let cluster = cluster.map_or_else(String::new, |at| format!("cluster = \"{at}\"\n"));
    let text = format!(
        "# The server that holds this folder: written at its start, removed at its stop.\n\
         listen = \"{listen}\"\nadmin = \"{admin}\"\n{cluster}"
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

/// Whether the directory `dir` is a repository's: whether it holds `store/format`.
pub(crate) fn is_repo<F: Fs>(fs: &F, dir: &Path) -> io::Result<bool> {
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

/// The directory of the repository `id` in the data folder `dir`.
pub fn repo_dir(dir: &Path, id: RepoId) -> PathBuf {
    dir.join(REPOS_DIR).join(id.to_string())
}

/// The directory of the repository `name` in the data folder `dir`, if it holds one, as
/// the records say: for the commands and the tests that reach a repository's stores.
///
/// # Errors
///
/// As [`Registry::load`].
pub async fn find<E: Env>(
    env: &E,
    dir: &Path,
    name: &RepoName,
) -> Result<Option<PathBuf>, FolderError> {
    let registry = Registry::load(env, dir).await?;
    Ok(registry
        .found(name.as_str())
        .map(|entry| repo_dir(dir, entry.record.id)))
}

/// Readies the data folder `dir` for a server, or for a command that holds its lock: the
/// start. Converts the repositories by name to repositories by id, each moved whole to its
/// directory once its record is written, so that a cut conversion is finished by the next
/// start, and a converted folder converts nothing; reads the records; writes every user's
/// file by ids, without the repositories being made and those being purged, whose grants
/// and key scopes go so; then removes those repositories, and what `tmp/` holds. So a
/// start finishes every purge a cut left ([`crate::lifecycle`]). Each step is idempotent:
/// a start cut short is finished by the next.
///
/// # Errors
///
/// [`FolderError::Io`] if the disk fails; [`FolderError::Invalid`] for a record that does
/// not read, or a name two records hold.
pub async fn prepare<E: Env>(env: &E, dir: &Path) -> Result<Arc<Registry>, FolderError> {
    let (converting, at) = (env.clone(), dir.to_path_buf());
    let loaded = env
        .blocking(move || {
            crate::convert::convert(&converting, &at)?;
            Registry::load_now(converting.fs(), &at)
        })
        .await?;
    let (registry, pending, purging) = (loaded.registry, loaded.pending, loaded.purging);
    let registry = Arc::new(registry);
    users::rewrite(env, dir, &registry)
        .await
        .map_err(|error| match error {
            users::UsersError::Folder(error) => error,
            error => FolderError::Invalid {
                file: users::users_dir(dir),
                why: error.to_string(),
            },
        })?;
    let (fs, at) = (env.fs().clone(), dir.to_path_buf());
    env.blocking(move || {
        for id in pending {
            discard_now(&fs, &at, id)?;
            tracing::warn!(id = %id, "removed a repository whose making was cut short");
        }
        for id in purging {
            discard_now(&fs, &at, id)?;
            tracing::warn!(target: "urdd::lifecycle", id = %id, "purged: a cut had left its purge unfinished");
        }
        clear_tmp(&fs, &at)
    })
    .await?;
    Ok(registry)
}

/// The table of the repositories of the data folder `dir`, for a command: readied first
/// ([`prepare`]) if no server holds the folder, read as it is if one does.
///
/// # Errors
///
/// As [`prepare`].
pub async fn registry<E: Env>(env: &E, dir: &Path) -> Result<Arc<Registry>, FolderError> {
    match try_lock(env, dir).await? {
        Some(lock) => {
            let ready = prepare(env, dir).await;
            drop(lock);
            ready
        }
        None => Ok(Arc::new(Registry::load(env, dir).await?)),
    }
}

/// Makes the repository of `record` in the data folder `dir`, being made: its stores and
/// the engine's state in `tmp/<id>/`, each step durable, with the marker `pending` and its
/// record. Moving it to `repos/<id>/` ([`enter`]), then removing the marker ([`finish`]),
/// makes it.
///
/// A cut before the move leaves `tmp/<id>/`, which the next start clears; after it, a
/// repository being made, which the next start removes ([`prepare`]).
///
/// # Errors
///
/// [`CreateError::Failed`] if the disk or a store fails.
pub(crate) async fn create<E: Env>(
    env: &E,
    dir: &Path,
    record: &Record,
) -> Result<(), CreateError> {
    let failed = |why: String| CreateError::Failed { why };
    let tmp = dir.join(TMP_DIR).join(record.id.to_string());
    let (fs, at) = (env.fs().clone(), tmp.clone());
    env.blocking(move || make_dirs(&fs, &at))
        .await
        .map_err(|error| failed(error.to_string()))?;
    let node = node(env, dir)
        .await
        .map_err(|error| failed(error.to_string()))?;
    let store = tmp.join(STORE_DIR);
    let local = Local::init(env.clone(), &store, Options::default().with_group(node))
        .await
        .map_err(|error| failed(error.to_string()))?;
    let meta = local.meta().clone();
    let made = Engine::init(env.clone(), local.clone(), meta).await;
    let closed = local.close().await;
    made.map_err(|error: EngineOpenError| failed(error.to_string()))?;
    closed.map_err(|error| failed(error.to_string()))?;
    let (fs, text) = (env.fs().clone(), record.to_toml());
    env.blocking(move || -> Result<(), FolderError> {
        write_file(&fs, &tmp.join(PENDING_FILE), b"")?;
        write_file(&fs, &tmp.join(RECORD_FILE), text.as_bytes())
    })
    .await
    .map_err(|error| failed(error.to_string()))
}

/// Moves the repository `id` being made from `tmp/<id>/` to `repos/<id>/` in the data
/// folder `dir` ([`create`]), and makes that durable.
///
/// # Errors
///
/// [`FolderError::Io`] if the disk fails.
pub(crate) async fn enter<E: Env>(env: &E, dir: &Path, id: RepoId) -> Result<(), FolderError> {
    let (fs, tmp, target) = (
        env.fs().clone(),
        dir.join(TMP_DIR).join(id.to_string()),
        repo_dir(dir, id),
    );
    env.blocking(move || {
        fs.rename(&tmp, &target).map_err(io_at("move", &tmp))?;
        for synced in [target.parent(), tmp.parent()].into_iter().flatten() {
            fs.sync_dir(synced).map_err(io_at("sync", synced))?;
        }
        Ok(())
    })
    .await
}

/// Writes `record` over the record of its repository in the data folder `dir`, whole.
///
/// # Errors
///
/// [`FolderError::Io`] if the disk fails.
pub(crate) async fn write_record<E: Env>(
    env: &E,
    dir: &Path,
    record: &Record,
) -> Result<(), FolderError> {
    let (fs, file, text) = (
        env.fs().clone(),
        repo_dir(dir, record.id).join(RECORD_FILE),
        record.to_toml(),
    );
    env.blocking(move || write_file(&fs, &file, text.as_bytes()))
        .await
}

/// Makes the repository `id` of the data folder `dir`, being made: removes its marker
/// `pending`, and makes that durable.
///
/// # Errors
///
/// [`FolderError::Io`] if the disk fails.
pub(crate) async fn finish<E: Env>(env: &E, dir: &Path, id: RepoId) -> Result<(), FolderError> {
    let (fs, at) = (env.fs().clone(), repo_dir(dir, id));
    env.blocking(move || {
        let marker = at.join(PENDING_FILE);
        fs.remove_file(&marker).map_err(io_at("remove", &marker))?;
        fs.sync_dir(&at).map_err(io_at("sync", &at))
    })
    .await
}

/// Removes the repository `id` of the data folder `dir`, if it is there: moves it to
/// `tmp/<id>/`, makes that durable, then removes it. A cut leaves it whole in `repos/`,
/// or in `tmp/`, which the next start clears.
///
/// # Errors
///
/// [`FolderError::Io`] if the disk fails.
pub(crate) async fn discard<E: Env>(env: &E, dir: &Path, id: RepoId) -> Result<(), FolderError> {
    let (fs, at) = (env.fs().clone(), dir.to_path_buf());
    env.blocking(move || discard_now(&fs, &at, id)).await
}

/// As [`discard`], on this thread.
fn discard_now<F: Fs>(fs: &F, dir: &Path, id: RepoId) -> Result<(), FolderError> {
    let (from, to) = (repo_dir(dir, id), dir.join(TMP_DIR).join(id.to_string()));
    remove_all(fs, &to)?;
    match fs.rename(&from, &to) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_at("move", &from)(error)),
    }
    for synced in [from.parent(), to.parent()].into_iter().flatten() {
        fs.sync_dir(synced).map_err(io_at("sync", synced))?;
    }
    remove_all(fs, &to)
}

/// Removes what `tmp/` of the data folder `dir` holds: repositories whose making or
/// removal was cut short.
fn clear_tmp<F: Fs>(fs: &F, dir: &Path) -> Result<(), FolderError> {
    let tmp = dir.join(TMP_DIR);
    let entries = match fs.read_dir(&tmp) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_at("list", &tmp)(error)),
    };
    for entry in entries {
        remove_all(fs, &tmp.join(&entry.name))?;
    }
    Ok(())
}

/// Removes `path` and all it holds, if it is there; a link is removed, never followed.
pub(crate) fn remove_all<F: Fs>(fs: &F, path: &Path) -> Result<(), FolderError> {
    let kind = match fs.metadata(path) {
        Ok(found) => found.kind,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_at("look at", path)(error)),
    };
    if kind == EntryKind::Dir {
        let entries = fs.read_dir(path).map_err(io_at("list", path))?;
        for entry in entries {
            remove_all(fs, &path.join(&entry.name))?;
        }
        fs.remove_dir(path).map_err(io_at("remove", path))
    } else {
        fs.remove_file(path).map_err(io_at("remove", path))
    }
}
