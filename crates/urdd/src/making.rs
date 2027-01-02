//! The making of a repository: its data in the folder of the server that makes it, and,
//! in one transaction of the cluster's directory, its record, its name, its first grants,
//! and the old name of another repository it takes.
//!
//! In this order, each step durable before the next:
//!
//! 1. the repository is made in `tmp/<id>/`, with the marker `pending`, then moved to
//!    `repos/<id>/`;
//! 2. one transaction of the directory writes its record, with this server as the holder
//!    of its data; its name; each first grant, in its user's entry; and, if its name is
//!    another repository's old name, that repository's record without it: conditional on
//!    each as the copy read it, so that of two makings of one name at once, one fails and
//!    is refused (see [`crate::copies`]);
//! 3. the marker is removed.
//!
//! A cut before 2 leaves a repository with its marker, which no record names: the next
//! start removes it. A cut after 2 leaves the marker beside a record: the next start
//! removes the marker. So a crash leaves either no repository and no grant, or both, and
//! the name is taken only then. A making refused at 2 removes what 1 made.

use std::fmt;
use std::path::Path;

use urd_auth::Op;
use urd_env::Env;

use crate::alone::{Alone, AloneError};
use crate::copies::stored::{self, Named};
use crate::copies::{ChangeError, Copies, Step, Tx, View};
use crate::folder::{self, FolderError};
use crate::names::RepoName;
use crate::registry::{Record, RepoId};
use crate::users::{Access, UserName, With};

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
    /// The disk, a store or the directory failed.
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

/// Makes the repository `making` in the data folder `dir`, its record and grants in the
/// directory of `copies`: see the [module documentation](self). Gives its id.
///
/// # Errors
///
/// [`MakeError`]: nothing is made, or the next start removes what was.
pub(crate) async fn make<E: Env>(
    env: &E,
    dir: &Path,
    copies: &Copies,
    making: &Making,
) -> Result<RepoId, MakeError> {
    let id = RepoId::draw(env).map_err(|error| MakeError::Failed(error.to_string()))?;
    let record = Record {
        holder: copies.node(),
        ..Record::new(env, id, making.name.clone(), making.public, &making.by)
    };
    // Refused before anything is made, from a copy read again if it refuses.
    if let Err(refused) = copies
        .check(|view| made(view, &record, making).map(drop))
        .await
    {
        return Err(refusal(refused));
    }
    if let Err(error) = create(env, dir, id).await {
        let _ = folder::discard(env, dir, id).await;
        return Err(error);
    }
    let written = copies
        .change(|view| match made(view, &record, making) {
            Ok(tx) => Step::Write(tx, ()),
            Err(refused) => Step::Refuse(refused),
        })
        .await;
    match written {
        Ok(()) => {}
        Err(ChangeError::Refused(refused)) => {
            let _ = folder::discard(env, dir, id).await;
            return Err(refused);
        }
        // Its outcome may be unknown: the next start keeps the repository if the record
        // is there, and removes it if not.
        Err(ChangeError::Failed(why)) => return Err(MakeError::Failed(why)),
    }
    if let Err(error) = folder::finish(env, dir, id).await {
        tracing::warn!(repo = making.name.as_str(), id = %id, %error, "made, its marker left: the next start removes it");
    }
    tracing::info!(repo = making.name.as_str(), id = %id, by = making.by, "made");
    Ok(id)
}

/// Makes the repository `making` in the data folder of a server alone, `dir`, which no
/// server holds, on the folder's directory ([`crate::alone`]), as `urdd repo create` does.
/// Gives its id.
///
/// # Errors
///
/// [`MakeError::Folder`] if a server holds the folder, it is a node of a cluster, or it
/// can't be read; the errors of the making otherwise.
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
    let alone = Box::pin(Alone::open(env, dir, lock))
        .await
        .map_err(|error| match error {
            AloneError::Folder(error) => MakeError::Folder(error),
            error => MakeError::Failed(error.to_string()),
        })?;
    let made = make(env, dir, alone.copies(), making).await;
    let closed = alone.close().await;
    let id = made?;
    closed.map_err(|error| MakeError::Failed(error.to_string()))?;
    Ok(id)
}

/// The error of a making refused before anything was made.
fn refusal(error: ChangeError<MakeError>) -> MakeError {
    match error {
        ChangeError::Refused(refused) => refused,
        ChangeError::Failed(why) => MakeError::Failed(why),
    }
}

/// Step 1 of a making: the repository `id` made in `tmp/`, being made, then moved into
/// `repos/`.
async fn create<E: Env>(env: &E, dir: &Path, id: RepoId) -> Result<(), MakeError> {
    let failed = |error: &dyn fmt::Display| MakeError::Failed(error.to_string());
    folder::create(env, dir, id)
        .await
        .map_err(|error| failed(&error))?;
    folder::enter(env, dir, id)
        .await
        .map_err(|error| failed(&error))
}

/// The transaction that makes the repository of `record`, with the first grants of
/// `making`, from `view`; or why it is refused.
fn made(view: &View<'_>, record: &Record, making: &Making) -> Result<Tx, MakeError> {
    let name = record.name.as_str();
    let mut tx = Tx::new();
    match view.named(name) {
        None => {}
        Some(Named::Name(other)) => {
            let made_by = view
                .record(other)
                .map_or_else(String::new, |other| other.made_by);
            return Err(MakeError::Exists { id: other, made_by });
        }
        // An old name: taken from the repository that had it.
        Some(Named::Old(other)) => {
            let mut had = view
                .record(other)
                .ok_or_else(|| MakeError::Failed("a name of no record".to_owned()))?;
            had.old_names.retain(|old| old.as_str() != name);
            tx.put(view, stored::record_key(other), stored::encode_record(&had));
        }
    }
    tx.put(
        view,
        stored::name_key(name),
        Named::Name(record.id).encode(),
    );
    tx.put(
        view,
        stored::record_key(record.id),
        stored::encode_record(record),
    );
    let ids = With {
        names: view.registry(),
        name,
        id: record.id,
    };
    for (user, op) in &making.grants {
        let mut found = match view.user(user.as_str()) {
            None => return Err(MakeError::NoUser(user.as_str().to_owned())),
            Some(Err(why)) => {
                return Err(MakeError::Failed(format!(
                    "the entry of the user {user} does not read: {why}"
                )));
            }
            Some(Ok(found)) => found,
        };
        found
            .set(name, Access::Op(*op))
            .map_err(|error| MakeError::Invalid(error.to_string()))?;
        let entry = stored::encode_user(&found, &ids)
            .map_err(|error| MakeError::Invalid(error.to_string()))?;
        tx.put(view, stored::user_key(user.as_str()), entry);
    }
    Ok(tx)
}
