//! A local repository, open: what `.urd` holds, how a command opens and closes it, and what
//! the failures of the layers below become.
//!
//! `.urd` holds three things:
//!
//! | Name | What it is |
//! |---|---|
//! | `config.toml` | the repository's configuration (see [`config`](crate::config)) |
//! | `store/` | the stores of objects and metadata, the directory `urd-local` owns |
//! | `wc/` | the files of the working copy: `wc/stat-cache`, what each file looked like when last read |
//!
//! **A repository is whole once the engine's state is made**: `urd init` makes it last,
//! after the directories and the stores. A `.urd` without it is `incomplete-repository` for
//! every command but `init`, which finishes it.
//!
//! **One command at a time.** Opening the store takes its lock for the whole command; a
//! command waits up to [`LOCK_WAIT`] for it, then fails with `in-use`. A command closes the
//! repository before it answers, so that the lock is free when it does.

use std::error::Error as StdError;
use std::path::{Path, PathBuf};
use std::time::Duration;

use urd_engine::{Engine, OpenError as EngineOpenError};
use urd_env::Env;
use urd_local::{Local, OpenError as LocalOpenError, Options};
use urd_meta::MetaBackend;

use crate::context::Context;
use crate::failure::{Details, Failure, io_kind};
use crate::repository::Location;

/// The directory of the stores, in `.urd`.
pub const STORE_DIR: &str = "store";

/// The directory of the working copy's own files, in `.urd`.
pub const WC_DIR: &str = "wc";

/// The stat cache, in [`WC_DIR`].
pub const STAT_CACHE_FILE: &str = "stat-cache";

/// How long a command waits for the lock of the store, when another command holds it.
pub const LOCK_WAIT: Duration = Duration::from_secs(5);

/// The options of the store: wait [`LOCK_WAIT`] for its lock.
pub(crate) fn store_options() -> Options {
    Options::default().with_lock_wait(LOCK_WAIT)
}

/// A repository, open: its place, its store, and the engine over it. The store's lock is
/// held until [`Repo::close`].
pub struct Repo<E: Env, M> {
    /// Where it is.
    pub location: Location,
    /// Its store.
    pub local: Local<E>,
    /// The engine over the store: the one door to the repository.
    pub engine: Engine<E, Local<E>, M>,
}

/// The directory of the store of the repository at `location`.
pub fn store_dir(location: &Location) -> PathBuf {
    location.dir.join(STORE_DIR)
}

/// The directory of the working copy's own files.
pub fn wc_dir(location: &Location) -> PathBuf {
    location.dir.join(WC_DIR)
}

/// Opens the repository at `location`: its store, waiting for the lock up to
/// [`LOCK_WAIT`], then the engine over it.
///
/// # Errors
///
/// `incomplete-repository` if its making did not finish; `in-use` if another command holds
/// the lock for the whole wait; `unknown-format` if a later version made it;
/// `damaged-repository` if a store is missing or does not open; `io` if the disk fails.
pub async fn open<E: Env>(
    env: &E,
    location: &Location,
) -> Result<Repo<E, impl MetaBackend + use<E>>, Failure> {
    let store = store_dir(location);
    let local = Local::open(env.clone(), &store, store_options())
        .await
        .map_err(|error| local_failure(&error, location))?;
    let meta = local.meta().clone();
    match Engine::open(env.clone(), local.clone(), meta).await {
        Ok(engine) => Ok(Repo {
            location: location.clone(),
            local,
            engine,
        }),
        Err(error) => {
            // The failure to report is the first one.
            let _ = local.close().await;
            Err(engine_open_failure(&error, location))
        }
    }
}

impl<E: Env, M> Repo<E, M> {
    /// Closes the store, and frees its lock. A failure to close is a warning in `context`:
    /// what the command wrote was durable before it returned.
    pub async fn close(self, context: &mut Context<E>) {
        close_local(&self.local, &self.location, context).await;
    }
}

/// Closes the store `local` of the repository at `location`, and frees its lock. A failure
/// to close is a warning: what the command wrote was durable before it returned.
pub(crate) async fn close_local<E: Env>(
    local: &Local<E>,
    location: &Location,
    context: &mut Context<E>,
) {
    if let Err(error) = local.close().await {
        context.warn(format!(
            "can't close the store {}: {error}",
            store_dir(location).display()
        ));
    }
}

/// The failure of a repository at `location` whose making did not finish.
pub(crate) fn incomplete(location: &Location) -> Failure {
    Failure::new(
        format!(
            "the repository in {} is incomplete: its making did not finish",
            location.dir.display()
        ),
        Some(format!(
            "run `urd init` again in {} to finish it",
            location.top.display()
        )),
        Details::IncompleteRepository {
            dir: location.dir.clone(),
        },
    )
}

/// What a failure to open or make the store of the repository at `location` is.
pub(crate) fn local_failure(error: &LocalOpenError, location: &Location) -> Failure {
    match error {
        LocalOpenError::Busy { lock } => Failure::new(
            format!(
                "the repository is in use: another command holds its lock, {}",
                lock.display()
            ),
            Some("try again once the other command is done".to_owned()),
            Details::InUse { lock: lock.clone() },
        ),
        LocalOpenError::NotARepository { .. } => incomplete(location),
        LocalOpenError::UnknownFormat { file, found } => {
            unknown_format(error, Some(file.clone()), found)
        }
        LocalOpenError::MissingStore { path } => damaged(error, path.clone()),
        LocalOpenError::Io { path, .. } => {
            Failure::system(format!("can't open the repository: {error}"), path, error)
        }
        LocalOpenError::Objects { dir: path, .. } | LocalOpenError::Meta { file: path, .. } => {
            if io_kind(error).is_some() {
                Failure::system(format!("can't open the repository: {error}"), path, error)
            } else {
                damaged(error, path.clone())
            }
        }
        // `Exists` only comes from making a store, which `init` handles; and any later kind.
        _ => damaged(error, store_dir(location)),
    }
}

/// What a failure to open the engine over the store of the repository at `location` is.
pub(crate) fn engine_open_failure(error: &EngineOpenError, location: &Location) -> Failure {
    match error {
        EngineOpenError::NotInitialised => incomplete(location),
        EngineOpenError::UnknownFormat { found } => unknown_format(error, None, found),
        EngineOpenError::Failed(_) => Failure::system(
            format!("can't open the repository: {error}"),
            &store_dir(location),
            error,
        ),
        _ => damaged(error, store_dir(location)),
    }
}

/// The failure of a repository whose format, `found` in `file`, this version can't read.
fn unknown_format(error: &dyn StdError, file: Option<PathBuf>, found: &[u8]) -> Failure {
    Failure::new(
        format!("can't open the repository: {error}"),
        Some("a later version of urd made it: use that version".to_owned()),
        Details::UnknownFormat {
            file,
            found: found.escape_ascii().to_string(),
        },
    )
}

/// The failure of a repository that is damaged at `path`, as `error` says.
pub(crate) fn damaged(error: &dyn StdError, path: PathBuf) -> Failure {
    Failure::new(
        format!("the repository is damaged: {error}"),
        None,
        Details::DamagedRepository { path },
    )
}

/// The path of `target` from `cwd`, for a person: relative, with `..` where needed, and the
/// system's separator. Both are absolute. Where no relative path leads from one to the
/// other (two drives of Windows), `target` as it is.
///
/// It compares the names of the two, never what the disk holds: a link on the way is not
/// followed.
pub fn for_person(cwd: &Path, target: &Path) -> PathBuf {
    let mut from = cwd.components().peekable();
    let mut to = target.components().peekable();
    // A path that starts elsewhere, as on another drive, can't be reached from `cwd`.
    match (from.peek(), to.peek()) {
        (Some(a), Some(b)) if a == b => {}
        _ => return target.to_path_buf(),
    }
    while let (Some(a), Some(b)) = (from.peek(), to.peek()) {
        if a != b {
            break;
        }
        from.next();
        to.next();
    }
    let mut path = PathBuf::new();
    for _ in from {
        path.push("..");
    }
    for name in to {
        path.push(name);
    }
    if path.as_os_str().is_empty() {
        path.push(".");
    }
    path
}
