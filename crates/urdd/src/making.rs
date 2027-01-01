//! The making of a repository: its directory, its name, its first grants and the record of
//! who made it, in one step that a crash never leaves half done.
//!
//! In this order, each step durable before the next:
//!
//! 1. the repository is made in `tmp/<id>/`, with its record and the marker `pending`; if
//!    its name is another repository's old name, that repository's record is written
//!    without it (`lifecycle::take`); then the repository is moved to `repos/<id>/`; the
//!    table of names holds it, being made, which no call reaches;
//! 2. each first grant is written in its user's file, by the repository's id;
//! 3. the marker is removed: the repository is made, and calls reach it.
//!
//! A cut before 1 ends leaves nothing in `repos/`, and an old name it took held by no
//! repository. A cut after, before 3 ends, leaves a
//! repository being made, which the next start removes, and with it its grants: the start
//! writes the users' files with the ids of the repositories made alone, then removes those
//! being made ([`folder::prepare`]). So a crash leaves either no repository and no grant,
//! or both, and the name is taken only then. A failure while the server runs undoes the
//! steps done, the grants first; if undoing fails too, the next start finishes it.
//!
//! Nothing else makes a repository in the folder meanwhile: a server makes them one at a
//! time, and a command holds the folder's lock ([`make_on_folder`]).

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use urd_auth::Op;
use urd_env::Env;

use crate::folder::{self, FolderError};
use crate::lifecycle::{self, LifeError};
use crate::names::RepoName;
use crate::registry::{Entry, Holder, Record, Registry, RepoId};
use crate::roster::Roster;
use crate::users::{self, Access, UserName, UsersError};

/// A repository to make.
#[derive(Clone, Debug)]
pub struct Making {
    /// Its name.
    pub name: RepoName,
    /// Whether a call with no token reads it.
    pub public: bool,
    /// Its first grants: each user, and the most it may do there.
    pub grants: Vec<(UserName, Op)>,
    /// The user of the token that makes it; empty for a command of the program.
    pub by: String,
}

/// Why a repository was not made.
#[derive(Debug)]
#[non_exhaustive]
pub enum MakeError {
    /// A repository of that name is there: its id, and who made it.
    Exists {
        /// Its id.
        id: RepoId,
        /// Who made it, as its record says.
        made_by: String,
    },
    /// A first grant names no user of the server.
    NoUser(String),
    /// A first grant is not valid.
    Invalid(String),
    /// The disk or a store failed.
    Failed(String),
    /// The data folder could not be readied, or a server holds it.
    Folder(FolderError),
}

impl fmt::Display for MakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exists { .. } => f.write_str("a repository of that name is there already"),
            Self::NoUser(name) => write!(f, "there is no user {name:?} to grant"),
            Self::Invalid(why) | Self::Failed(why) => f.write_str(why),
            Self::Folder(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for MakeError {}

/// Makes the repository `making` in the data folder `dir`, which no server holds: takes the
/// folder's lock, readies the folder ([`folder::prepare`]), and makes the repository. What
/// `urdd repo create` does without a server.
///
/// # Errors
///
/// [`MakeError::Folder`] if a server, or another command, holds the folder, or it can't be
/// readied; [`MakeError::Exists`] if a repository has the name, [`MakeError::NoUser`] if a
/// first grant names a user that is not there, [`MakeError::Failed`] if the disk fails:
/// nothing is made, or the next start removes what was.
pub async fn make_on_folder<E: Env>(
    env: &E,
    dir: &Path,
    making: &Making,
) -> Result<RepoId, MakeError> {
    let lock = folder::try_lock(env, dir)
        .await
        .map_err(MakeError::Folder)?
        .ok_or_else(|| {
            MakeError::Folder(FolderError::Busy {
                lock: dir.join(folder::LOCK_FILE),
            })
        })?;
    let made = make_locked(env, dir, making).await;
    drop(lock);
    made
}

/// As [`make_on_folder`], the folder's lock held.
pub(crate) async fn make_locked<E: Env>(
    env: &E,
    dir: &Path,
    making: &Making,
) -> Result<RepoId, MakeError> {
    let registry = folder::prepare(env, dir).await.map_err(MakeError::Folder)?;
    make(env, dir, &registry, None, making).await
}

/// Makes the repository `making` in the data folder `dir`, whose repositories `registry`
/// names and whose users `roster` holds, if a server does: see the [module
/// documentation](self). Gives its id.
///
/// # Errors
///
/// [`MakeError`]: nothing is made, or the next start removes what was.
pub(crate) async fn make<E: Env>(
    env: &E,
    dir: &Path,
    registry: &Arc<Registry>,
    roster: Option<&Arc<Roster>>,
    making: &Making,
) -> Result<RepoId, MakeError> {
    let name = making.name.as_str();
    if let Some(Holder::Name(entry)) = registry.holder(name) {
        return Err(MakeError::Exists {
            id: entry.record.id,
            made_by: entry.record.made_by.clone(),
        });
    }
    check_users(env, dir, registry, roster, making).await?;
    let id = RepoId::draw(env).map_err(|error| MakeError::Failed(error.to_string()))?;
    let record = Record::new(env, id, making.name.clone(), making.public, &making.by);
    if let Err(error) = create(env, dir, registry, &record).await {
        let _ = folder::discard(env, dir, id).await;
        return Err(error);
    }
    registry.insert(Entry {
        record: record.clone(),
        pending: true,
    });
    let granted = grant(env, dir, registry, roster, making).await;
    let made = match granted {
        Ok(()) => folder::finish(env, dir, id)
            .await
            .map_err(|error| MakeError::Failed(error.to_string())),
        Err(error) => Err(error),
    };
    if let Err(error) = made {
        undo(env, dir, registry, roster, making, id).await;
        return Err(error);
    }
    registry.insert(Entry {
        record,
        pending: false,
    });
    tracing::info!(repo = name, id = %id, by = making.by, "made");
    Ok(id)
}

/// Step 1 of a making: the repository of `record` made in `tmp/`, being made; the old name
/// it takes, if its name is one, dropped from the record that holds it; then the repository
/// moved into `repos/`.
async fn create<E: Env>(
    env: &E,
    dir: &Path,
    registry: &Registry,
    record: &Record,
) -> Result<(), MakeError> {
    let failed = |error: &dyn fmt::Display| MakeError::Failed(error.to_string());
    folder::create(env, dir, record)
        .await
        .map_err(|error| failed(&error))?;
    match lifecycle::take(env, dir, registry, &record.name, None).await {
        Ok(()) => {}
        Err(LifeError::Taken(id)) => {
            let made_by = registry
                .by_id(id)
                .map_or_else(String::new, |entry| entry.record.made_by.clone());
            return Err(MakeError::Exists { id, made_by });
        }
        Err(error) => return Err(failed(&error)),
    }
    folder::enter(env, dir, record.id)
        .await
        .map_err(|error| failed(&error))
}

/// Checks that every user of the first grants of `making` is there, before anything is
/// written.
async fn check_users<E: Env>(
    env: &E,
    dir: &Path,
    registry: &Arc<Registry>,
    roster: Option<&Arc<Roster>>,
    making: &Making,
) -> Result<(), MakeError> {
    for (user, _) in &making.grants {
        let found = match roster {
            Some(roster) => roster.fresh(env, dir, user).await,
            None => users::read_with(env, dir, user, registry).await,
        };
        match found {
            Ok(Some(_)) => {}
            Ok(None) => return Err(MakeError::NoUser(user.as_str().to_owned())),
            Err(error) => return Err(MakeError::Failed(error.to_string())),
        }
    }
    Ok(())
}

/// Writes the first grants of `making`, each in its user's file.
async fn grant<E: Env>(
    env: &E,
    dir: &Path,
    registry: &Arc<Registry>,
    roster: Option<&Arc<Roster>>,
    making: &Making,
) -> Result<(), MakeError> {
    for (user, op) in &making.grants {
        set(
            env,
            dir,
            registry,
            roster,
            user,
            &making.name,
            Access::Op(*op),
        )
        .await
        .map_err(|error| match error {
            UsersError::NoUser(name) => MakeError::NoUser(name),
            UsersError::Invalid(why) => MakeError::Invalid(why),
            error => MakeError::Failed(error.to_string()),
        })?;
    }
    Ok(())
}

/// Undoes the making of the repository `id`, being made: takes back its grants, then
/// removes it. What fails is left for the next start, which removes a repository being made
/// with its grants.
async fn undo<E: Env>(
    env: &E,
    dir: &Path,
    registry: &Arc<Registry>,
    roster: Option<&Arc<Roster>>,
    making: &Making,
    id: RepoId,
) {
    let mut whole = true;
    for (user, _) in &making.grants {
        let taken = set(env, dir, registry, roster, user, &making.name, Access::None).await;
        whole &= taken.is_ok();
    }
    // Out of the table, so that the name may be tried again: a repository left on the
    // disk is being made still, and the next start removes it.
    registry.remove(id);
    if whole {
        whole = folder::discard(env, dir, id).await.is_ok();
    }
    if !whole {
        tracing::error!(
            repo = making.name.as_str(),
            id = %id,
            "can't undo the making of the repository: the next start removes it"
        );
    }
}

/// Gives `user` `access` on the repository `name`, in its file.
async fn set<E: Env>(
    env: &E,
    dir: &Path,
    registry: &Arc<Registry>,
    roster: Option<&Arc<Roster>>,
    user: &UserName,
    name: &RepoName,
    access: Access,
) -> Result<(), UsersError> {
    let (wanted, name) = (user.clone(), name.as_str().to_owned());
    users::change_kept(env, dir, user, registry, roster.cloned(), move |found| {
        let mut found = found.ok_or_else(|| UsersError::NoUser(wanted.as_str().to_owned()))?;
        found.set(&name, access)?;
        Ok((found, ()))
    })
    .await
}
