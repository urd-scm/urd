//! The life of a repository after its making: renamed, deleted to the trash, restored,
//! purged; and the sweep, which purges what stayed in the trash too long.
//!
//! Each change writes the repository's record whole (`folder::write_record`: a draft,
//! synced, renamed over the record, its directory synced), then changes the table in memory
//! the same way (`Registry::insert`): a call sees a change only once it is durable. One
//! change runs at a time, a making included: in a server under its lock of makings, in a
//! command under the folder's lock. The functions here act on the folder and the table
//! alone; the server closes a repository it holds open around them (`crate::repos`).
//!
//! # Delete, and restore
//!
//! A delete writes `deleted`, the time, in the record: the repository is in the trash. No
//! call reaches it but its restoring and its purge, and to every other call it answers as a
//! name the server does not hold, word for word. It keeps its name and its old names, which
//! no other repository takes meanwhile; its grants stay in the users' files, so that a
//! restore gives back everything. A restore writes the record without `deleted`.
//!
//! Each is one durable write: a cut leaves the record before it, or after.
//!
//! # Purge
//!
//! A purge removes a repository, live or in the trash, for good. In this order, each step
//! durable before the next:
//!
//! 1. the record says `purging`: from then no call reaches the repository, and no user's
//!    file may name it ([`Registry::name_of`]);
//! 2. every user's file is written without its grants and the key scopes that name it
//!    (`users::rewrite`): a file that names a repository the table does not name reads
//!    without it;
//! 3. its directory is removed, its record with it (`folder::discard`: moved to `tmp/`,
//!    then removed);
//! 4. the table forgets it: its name and its old names are free.
//!
//! A cut before 1 ends leaves the repository as it was. A cut after leaves a record that
//! says `purging`, or none: a start reads no repository of a record that says `purging`,
//! writes the users' files by the ids of those it read, then removes the directory
//! ([`folder::prepare`]), which is steps 2 to 4 again, each idempotent. So a purge that
//! began always ends, and a repository is never gone while a user's file still names it:
//! its grants go before its directory. A repository is purged only by a purge asked for,
//! or by the sweep once it stayed in the trash for the configured time; a restore never
//! races a purge, as one change runs at a time and a purge that began is no longer in the
//! trash.
//!
//! The call that purges returns once step 1 is durable; the server does the rest in the
//! background, having closed the repository if it held it open.
//!
//! # The sweep
//!
//! At its start and then every [`SWEEP_EVERY`], the server purges the repositories that
//! have been in the trash for `repos.trash_days` days or more, by the time of its clock:
//! one at a time, each logged, each as a purge asked for. A repository restored before
//! then is kept whole.
//!
//! # Rename
//!
//! A rename gives a live repository a new name. The name it had becomes its newest old
//! name: a call that gives it still reaches the repository, and its answer says where it
//! moved. A name is refused if it is a repository's name, in whatever state, the trash
//! included. If it is another repository's old name, the rename takes it, in this order:
//!
//! 1. the record of the other repository is written without that old name; the table
//!    changes with it, and the name reaches nothing;
//! 2. the record of this repository is written with the new name, its old name first of
//!    its old names; the table changes with it.
//!
//! A cut between the two leaves the name held by neither: the other repository lost a way
//! to be called, as the rename asked, and the rename did not happen. So an old name is
//! never on two records. A making takes an old name in the same way, its step 1 before the
//! repository moves into `repos/` ([`crate::making`]). A record keeps [`MAX_OLD_NAMES`]
//! old names: a rename past them drops the oldest.
//!
//! Renaming back to an old name of its own takes nothing from another: the name leaves the
//! old names, and the name it had enters them.
//!
//! The users' files name repositories by id, so a rename writes none of them; a token
//! minted since repositories had ids names them by id too, and reaches the repository by
//! any of its names, and never another that takes one of them ([`urd_auth::Repos::Id`]). A
//! token that names a repository by its name reaches what that name reaches: the
//! repository, until another one takes its old name.

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use urd_env::Env;

use crate::folder::{self, FolderError};
use crate::names::RepoName;
use crate::registry::{Entry, Holder, MAX_OLD_NAMES, Record, Registry, RepoId};
use crate::users::{self, UsersError, seconds};

/// How often the server sweeps the trash.
pub const SWEEP_EVERY: Duration = Duration::from_hours(1);

/// How long a day is, in seconds, for the time a repository stays in the trash.
const DAY: u64 = 24 * 60 * 60;

/// Why a change of a repository was not made.
#[derive(Debug)]
#[non_exhaustive]
pub enum LifeError {
    /// No repository of that name is in the state the change needs.
    NotFound,
    /// The name is held by another repository, in whatever state: its id.
    Taken(RepoId),
    /// The disk failed: the change is not made, or the next start finishes it.
    Failed(String),
}

impl fmt::Display for LifeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("no such repository"),
            Self::Taken(id) => write!(f, "another repository, {id}, holds the name"),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for LifeError {}

impl From<FolderError> for LifeError {
    fn from(error: FolderError) -> Self {
        Self::Failed(error.to_string())
    }
}

/// Writes `record` over the record of its repository in the data folder `dir`, durably,
/// then puts it in `registry`: the one step of every change here.
async fn write<E: Env>(
    env: &E,
    dir: &Path,
    registry: &Registry,
    record: Record,
) -> Result<Record, LifeError> {
    folder::write_record(env, dir, &record).await?;
    registry.insert(Entry {
        record: record.clone(),
        pending: false,
    });
    Ok(record)
}

/// Deletes the repository `id`, live, to the trash: its record says when. Gives its record.
///
/// # Errors
///
/// [`LifeError::NotFound`] if it is not live; [`LifeError::Failed`] if the disk fails.
pub(crate) async fn delete<E: Env>(
    env: &E,
    dir: &Path,
    registry: &Registry,
    id: RepoId,
) -> Result<Record, LifeError> {
    let entry = registry
        .by_id(id)
        .filter(|entry| entry.is_live())
        .ok_or(LifeError::NotFound)?;
    let record = Record {
        deleted: Some(seconds(env)),
        ..entry.record.clone()
    };
    let record = write(env, dir, registry, record).await?;
    tracing::info!(target: "urdd::lifecycle", repo = record.name.as_str(), id = %id, "deleted: in the trash");
    Ok(record)
}

/// Restores the repository `id` from the trash: its record without `deleted`. A live one
/// is left as it is. Gives its record.
///
/// # Errors
///
/// [`LifeError::NotFound`] if it is neither in the trash nor live; [`LifeError::Failed`] if
/// the disk fails.
pub(crate) async fn restore<E: Env>(
    env: &E,
    dir: &Path,
    registry: &Registry,
    id: RepoId,
) -> Result<Record, LifeError> {
    let entry = registry
        .by_id(id)
        .filter(|entry| entry.is_trashed() || entry.is_live())
        .ok_or(LifeError::NotFound)?;
    if entry.is_live() {
        return Ok(entry.record.clone());
    }
    let record = Record {
        deleted: None,
        ..entry.record.clone()
    };
    let record = write(env, dir, registry, record).await?;
    tracing::info!(target: "urdd::lifecycle", repo = record.name.as_str(), id = %id, "restored from the trash");
    Ok(record)
}

/// Begins the purge of the repository `id`, live or in the trash: step 1, its record says
/// `purging`. Gives its record. The caller closes the repository if it holds it open, then
/// finishes the purge ([`finish_purge`]).
///
/// # Errors
///
/// [`LifeError::NotFound`] if it is neither live nor in the trash; [`LifeError::Failed`] if
/// the disk fails.
pub(crate) async fn begin_purge<E: Env>(
    env: &E,
    dir: &Path,
    registry: &Registry,
    id: RepoId,
) -> Result<Record, LifeError> {
    let entry = registry
        .by_id(id)
        .filter(|entry| entry.is_live() || entry.is_trashed())
        .ok_or(LifeError::NotFound)?;
    let record = Record {
        purging: true,
        ..entry.record.clone()
    };
    let record = write(env, dir, registry, record).await?;
    tracing::info!(target: "urdd::lifecycle", repo = record.name.as_str(), id = %id, "purging");
    Ok(record)
}

/// Finishes the purge of the repository `id`, which [`begin_purge`] began and no one holds
/// open: steps 2 to 4, the users' files written without it, its directory removed, the
/// table without it.
///
/// # Errors
///
/// [`LifeError::Failed`] if the disk fails: the next start finishes the purge.
pub(crate) async fn finish_purge<E: Env>(
    env: &E,
    dir: &Path,
    registry: &Arc<Registry>,
    id: RepoId,
) -> Result<(), LifeError> {
    let name = registry
        .by_id(id)
        .filter(|entry| entry.record.purging)
        .map(|entry| entry.record.name.as_str().to_owned())
        .ok_or(LifeError::NotFound)?;
    users::rewrite(env, dir, registry)
        .await
        .map_err(|error: UsersError| LifeError::Failed(error.to_string()))?;
    folder::discard(env, dir, id).await?;
    registry.remove(id);
    tracing::info!(target: "urdd::lifecycle", repo = name, id = %id, "purged");
    Ok(())
}

/// Renames the repository `id`, live, `to`: see the [module documentation](self), which
/// says the order of its writes. Gives its record.
///
/// # Errors
///
/// [`LifeError::NotFound`] if it is not live; [`LifeError::Taken`] if `to` is another
/// repository's name; [`LifeError::Failed`] if the disk fails.
pub(crate) async fn rename<E: Env>(
    env: &E,
    dir: &Path,
    registry: &Registry,
    id: RepoId,
    to: &RepoName,
) -> Result<Record, LifeError> {
    let entry = registry
        .by_id(id)
        .filter(|entry| entry.is_live())
        .ok_or(LifeError::NotFound)?;
    if entry.record.name == *to {
        return Ok(entry.record.clone());
    }
    take(env, dir, registry, to, Some(id)).await?;
    let record = renamed(&entry.record, to);
    let record = write(env, dir, registry, record).await?;
    tracing::info!(
        target: "urdd::lifecycle",
        repo = record.name.as_str(),
        from = entry.record.name.as_str(),
        id = %id,
        "renamed"
    );
    Ok(record)
}

/// `record`, named `to`: the name it had first of its old names, `to` out of them, at most
/// [`MAX_OLD_NAMES`] kept, the oldest dropped.
fn renamed(record: &Record, to: &RepoName) -> Record {
    let mut old_names = vec![record.name.clone()];
    old_names.extend(record.old_names.iter().filter(|old| *old != to).cloned());
    old_names.truncate(MAX_OLD_NAMES);
    Record {
        name: to.clone(),
        old_names,
        ..record.clone()
    }
}

/// Readies the name `name` for the repository `taker`, or for one being made if `None`:
/// refused if it is a repository's name; if it is the old name of another repository,
/// that repository's record is written without it, durably, and the table changes with it.
/// An old name of the taker's own is left: its rename drops it.
///
/// # Errors
///
/// [`LifeError::Taken`] if `name` is a repository's name; [`LifeError::Failed`] if the disk
/// fails.
pub(crate) async fn take<E: Env>(
    env: &E,
    dir: &Path,
    registry: &Registry,
    name: &RepoName,
    taker: Option<RepoId>,
) -> Result<(), LifeError> {
    let holder = match registry.holder(name.as_str()) {
        None => return Ok(()),
        Some(Holder::Name(entry)) => return Err(LifeError::Taken(entry.record.id)),
        Some(Holder::Old(holder)) if Some(holder) == taker => return Ok(()),
        Some(Holder::Old(holder)) => holder,
    };
    let entry = registry.by_id(holder).ok_or(LifeError::NotFound)?;
    let record = Record {
        old_names: entry
            .record
            .old_names
            .iter()
            .filter(|old| *old != name)
            .cloned()
            .collect(),
        ..entry.record.clone()
    };
    write(env, dir, registry, record).await?;
    tracing::info!(
        target: "urdd::lifecycle",
        name = name.as_str(),
        from = %holder,
        "an old name taken: it no longer reaches the repository that had it"
    );
    Ok(())
}

/// The repositories of `registry` in the trash for `days` days or more at the time `now`,
/// in seconds since 1970: those the sweep purges.
pub(crate) fn expired(registry: &Registry, days: u32, now: u64) -> Vec<RepoId> {
    let kept = u64::from(days).saturating_mul(DAY);
    registry
        .in_trash()
        .into_iter()
        .filter(|entry| {
            entry
                .record
                .deleted
                .is_some_and(|deleted| now.saturating_sub(deleted) >= kept)
        })
        .map(|entry| entry.record.id)
        .collect()
}
