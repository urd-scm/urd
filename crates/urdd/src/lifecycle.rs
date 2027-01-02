//! The life of a repository after its making: renamed, deleted to the trash, restored,
//! made public or private, purged; and the sweep, which purges what stayed in the trash
//! too long.
//!
//! Each change is one transaction of the cluster's directory, made from the node's copy of
//! the registry and conditional on what it read ([`crate::copies`]): the repository's
//! record, and the names it takes or frees. A call sees a change once it is durable in the
//! directory; a change that takes rights away (a delete, a purge, a repository made
//! private) is answered once every node serving calls holds it, or can answer no call
//! without it. Two changes of one repository through different nodes at once leave it as
//! one after the other would: the second, made from a record the first changed, fails and
//! is made again from the record as the first left it.
//!
//! The server that holds a repository's data closes it when it is deleted or its purge
//! begins, wherever the change was made ([`crate::repos`]).
//!
//! # Delete, and restore
//!
//! A delete writes `deleted`, the time, in the record: the repository is in the trash. No
//! call reaches it but its restoring and its purge, and to every other call it answers as a
//! name the server does not hold, word for word. It keeps its name and its old names, which
//! no other repository takes meanwhile; its grants stay in the users' entries, so that a
//! restore gives back everything. A restore writes the record without `deleted`.
//!
//! # Purge
//!
//! A purge removes a repository, live or in the trash, for good. In this order, each step
//! durable before the next:
//!
//! 1. the record says `purging`: from then no call reaches the repository, and no user's
//!    entry may name it ([`Registry::name_of`]); the call that purges is answered here;
//! 2. the server that holds its data closes it, then writes every user's entry that names
//!    it without its grants and the key scopes that name it, one transaction per user;
//! 3. it removes its data (`folder::discard`: moved to `tmp/`, then removed);
//! 4. one transaction deletes its record and its names: they are free.
//!
//! A cut after 1 leaves a record that says `purging`, which the holder finds at its next
//! start, or at once if it runs, and finishes: each step again, each idempotent. So a purge
//! that began always ends, and a repository is never gone while a user's entry still names
//! it: its grants go before its data and its record.
//!
//! # The sweep
//!
//! At its start and then every [`SWEEP_EVERY`], each server purges the repositories it
//! holds that have been in the trash for `repos.trash_days` days or more, by the time of
//! its clock: one at a time, each logged, each as a purge asked for. A repository restored
//! before then is kept whole.
//!
//! # Rename
//!
//! A rename gives a live repository a new name. The name it had becomes its newest old
//! name: a call that gives it still reaches the repository, and its answer says where it
//! moved. A name is refused if it is a repository's name, in whatever state, the trash
//! included. If it is another repository's old name, the rename takes it, in the same
//! transaction: that repository's record without it, and the name's key to this one. A
//! record keeps [`MAX_OLD_NAMES`] old names: a rename past them drops the oldest, whose key
//! goes. Renaming back to an old name of its own takes nothing from another: the name
//! leaves the old names, and the name it had enters them.
//!
//! The users' entries name repositories by id, so a rename writes none of them; a token
//! minted since repositories had ids names them by id too, and reaches the repository by
//! any of its names, and never another that takes one of them ([`urd_auth::Repos::Id`]). A
//! token that names a repository by its name reaches what that name reaches: the
//! repository, until another one takes its old name.

use std::fmt;
use std::path::Path;
use std::time::Duration;

use urd_env::Env;

use crate::copies::stored::{self, Named};
use crate::copies::{ChangeError, Copies, Step, Tx, View};
use crate::folder::{self, FolderError};
use crate::names::RepoName;
use crate::registry::{MAX_OLD_NAMES, Record, Registry, RepoId};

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

impl From<ChangeError<Self>> for LifeError {
    fn from(error: ChangeError<Self>) -> Self {
        match error {
            ChangeError::Refused(refused) => refused,
            ChangeError::Failed(why) => Self::Failed(why),
        }
    }
}

/// The record of the repository `id` in `view`, if `state` keeps it.
fn record_in(
    view: &View<'_>,
    id: RepoId,
    state: impl Fn(&Record) -> bool,
) -> Result<Record, LifeError> {
    view.record(id)
        .filter(|record| state(record))
        .ok_or(LifeError::NotFound)
}

/// Whether `record` is live: neither in the trash nor being purged.
fn live(record: &Record) -> bool {
    record.deleted.is_none() && !record.purging
}

/// Whether `record` is in the trash, and its purge did not begin.
fn trashed(record: &Record) -> bool {
    record.deleted.is_some() && !record.purging
}

/// Writes `record` over the record of its repository in the directory of `copies`, if the
/// repository `id` is as `state` keeps it, the record made by `change` from the one there;
/// as a change that takes rights away if `removes`. Gives the record written, or the one
/// there if `change` gives it back unchanged.
async fn write(
    copies: &Copies,
    id: RepoId,
    state: impl Fn(&Record) -> bool,
    change: impl Fn(&Record) -> Record,
    removes: bool,
) -> Result<Record, LifeError> {
    let written = copies
        .change(|view| {
            let record = match record_in(view, id, &state) {
                Ok(record) => record,
                Err(refused) => return Step::Refuse(refused),
            };
            let changed = change(&record);
            if changed == record {
                return Step::Done(record);
            }
            let mut tx = Tx::new();
            tx.put(
                view,
                stored::record_key(id),
                stored::encode_record(&changed),
            );
            if removes {
                tx.removes();
            }
            Step::Write(tx, changed)
        })
        .await?;
    Ok(written)
}

/// Deletes the repository `id`, live, to the trash, at `now`, in seconds since 1970: its
/// record says when. Gives its record.
///
/// # Errors
///
/// [`LifeError::NotFound`] if it is not live; [`LifeError::Failed`] if the directory
/// fails.
pub(crate) async fn delete(copies: &Copies, id: RepoId, now: u64) -> Result<Record, LifeError> {
    let deleted = |record: &Record| Record {
        deleted: Some(now),
        ..record.clone()
    };
    let record = write(copies, id, live, deleted, true).await?;
    tracing::info!(target: "urdd::lifecycle", repo = record.name.as_str(), id = %id, "deleted: in the trash");
    Ok(record)
}

/// Restores the repository `id` from the trash: its record without `deleted`. A live one
/// is left as it is. Gives its record.
///
/// # Errors
///
/// [`LifeError::NotFound`] if it is neither in the trash nor live; [`LifeError::Failed`] if
/// the directory fails.
pub(crate) async fn restore(copies: &Copies, id: RepoId) -> Result<Record, LifeError> {
    let restored = |record: &Record| Record {
        deleted: None,
        ..record.clone()
    };
    let either = |record: &Record| live(record) || trashed(record);
    let record = write(copies, id, either, restored, false).await?;
    tracing::info!(target: "urdd::lifecycle", repo = record.name.as_str(), id = %id, "restored from the trash");
    Ok(record)
}

/// Makes the repository `id`, live, public or private. Gives its record.
///
/// # Errors
///
/// [`LifeError::NotFound`] if it is not live; [`LifeError::Failed`] if the directory
/// fails.
pub(crate) async fn set_public(
    copies: &Copies,
    id: RepoId,
    public: bool,
) -> Result<Record, LifeError> {
    let set = |record: &Record| Record {
        public,
        ..record.clone()
    };
    write(copies, id, live, set, !public).await
}

/// Begins the purge of the repository `id`, live or in the trash: step 1, its record says
/// `purging`. Gives its record. The server that holds it finishes the purge
/// ([`finish_purge`]).
///
/// # Errors
///
/// [`LifeError::NotFound`] if it is neither live nor in the trash; [`LifeError::Failed`] if
/// the directory fails.
pub(crate) async fn begin_purge(copies: &Copies, id: RepoId) -> Result<Record, LifeError> {
    let purging = |record: &Record| Record {
        purging: true,
        ..record.clone()
    };
    let either = |record: &Record| live(record) || trashed(record);
    let record = write(copies, id, either, purging, true).await?;
    tracing::info!(target: "urdd::lifecycle", repo = record.name.as_str(), id = %id, "purging");
    Ok(record)
}

/// Finishes the purge of the repository `id`, which [`begin_purge`] began, held in the data
/// folder `dir` and open to no call: steps 2 to 4, each user's entry written without it,
/// its data removed, its record and names deleted.
///
/// # Errors
///
/// [`LifeError::NotFound`] if its purge did not begin; [`LifeError::Failed`] if the disk
/// or the directory fails: the next start finishes the purge.
pub(crate) async fn finish_purge<E: Env>(
    env: &E,
    dir: &Path,
    copies: &Copies,
    id: RepoId,
) -> Result<(), LifeError> {
    let name = copies
        .view(|view| view.record(id))
        .filter(|record| record.purging)
        .map(|record| record.name.as_str().to_owned())
        .ok_or(LifeError::NotFound)?;
    let hex = id.to_string();
    let named: Vec<String> = copies.view(|view| {
        view.users()
            .filter(|(_, entry)| contains(&entry.value, hex.as_bytes()))
            .filter_map(|(key, _)| stored::user_of_key(key).ok())
            .map(|name| name.as_str().to_owned())
            .collect()
    });
    for user in named {
        without(copies, &user, &hex).await?;
    }
    folder::discard(env, dir, id).await?;
    copies
        .change(|view| {
            let Some(record) = view.record(id) else {
                return Step::Done(());
            };
            let mut tx = Tx::new();
            tx.delete(view, stored::record_key(id));
            for (key, _) in stored::names_of(&record) {
                let ours = view
                    .entry(&key)
                    .and_then(|entry| Named::decode(&entry.value).ok())
                    .is_some_and(|named| named.id() == id);
                if ours {
                    tx.delete(view, key);
                }
            }
            Step::<(), LifeError>::Write(tx, ())
        })
        .await?;
    tracing::info!(target: "urdd::lifecycle", repo = name, id = %id, "purged");
    Ok(())
}

/// Writes the entry of the user `user` without the repository of the id `hex`, which is
/// being purged: as the copy reads it, which leaves out a repository being purged.
async fn without(copies: &Copies, user: &str, hex: &str) -> Result<(), LifeError> {
    copies
        .change(|view| {
            let key = stored::user_key(user);
            let Some(entry) = view.entry(&key) else {
                return Step::Done(());
            };
            if !contains(&entry.value, hex.as_bytes()) {
                return Step::Done(());
            }
            let rewritten = match view.user(user) {
                Some(Ok(found)) => stored::encode_user(&found, view.registry()),
                Some(Err(why)) => return Step::Refuse(LifeError::Failed(why)),
                None => return Step::Done(()),
            };
            match rewritten {
                Ok(value) => {
                    let mut tx = Tx::new();
                    tx.put(view, key, value);
                    Step::Write(tx, ())
                }
                Err(error) => Step::Refuse(LifeError::Failed(error.to_string())),
            }
        })
        .await?;
    Ok(())
}

/// Whether `haystack` holds `needle`.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Renames the repository `id`, live, `to`: see the [module documentation](self). Gives
/// its record.
///
/// # Errors
///
/// [`LifeError::NotFound`] if it is not live; [`LifeError::Taken`] if `to` is another
/// repository's name; [`LifeError::Failed`] if the directory fails.
pub(crate) async fn rename(
    copies: &Copies,
    id: RepoId,
    to: &RepoName,
) -> Result<Record, LifeError> {
    let (record, from) = copies.change(|view| renaming(view, id, to)).await?;
    if let Some(from) = from {
        tracing::info!(
            target: "urdd::lifecycle",
            repo = record.name.as_str(),
            from = from.as_str(),
            id = %id,
            "renamed"
        );
    }
    Ok(record)
}

/// The step of the rename of the repository `id` to `to`, from `view`: the record written,
/// and the name it had.
fn renaming(
    view: &View<'_>,
    id: RepoId,
    to: &RepoName,
) -> Step<(Record, Option<RepoName>), LifeError> {
    let record = match record_in(view, id, live) {
        Ok(record) => record,
        Err(refused) => return Step::Refuse(refused),
    };
    if record.name == *to {
        return Step::Done((record, None));
    }
    let mut tx = Tx::new();
    match view.named(to.as_str()) {
        None => {}
        Some(Named::Name(other)) => return Step::Refuse(LifeError::Taken(other)),
        Some(Named::Old(other)) if other == id => {}
        Some(Named::Old(other)) => {
            let Some(mut had) = view.record(other) else {
                return Step::Refuse(LifeError::Failed("a name of no record".to_owned()));
            };
            had.old_names.retain(|old| old != to);
            tx.put(view, stored::record_key(other), stored::encode_record(&had));
            tracing::info!(
                target: "urdd::lifecycle",
                name = to.as_str(),
                from = %other,
                "an old name taken: it no longer reaches the repository that had it"
            );
        }
    }
    let renamed = renamed(&record, to);
    tx.put(
        view,
        stored::name_key(to.as_str()),
        Named::Name(id).encode(),
    );
    tx.put(
        view,
        stored::name_key(record.name.as_str()),
        Named::Old(id).encode(),
    );
    for dropped in record
        .old_names
        .iter()
        .filter(|old| *old != to && !renamed.old_names.contains(old))
    {
        tx.delete(view, stored::name_key(dropped.as_str()));
    }
    tx.put(
        view,
        stored::record_key(id),
        stored::encode_record(&renamed),
    );
    Step::Write(tx, (renamed, Some(record.name)))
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

/// The repositories of `registry` held by the node `node` in the trash for `days` days or
/// more at the time `now`, in seconds since 1970: those its sweep purges.
pub(crate) fn expired(registry: &Registry, node: u64, days: u32, now: u64) -> Vec<RepoId> {
    let kept = u64::from(days).saturating_mul(DAY);
    registry
        .in_trash()
        .into_iter()
        .filter(|entry| entry.record.holder == node)
        .filter(|entry| {
            entry
                .record
                .deleted
                .is_some_and(|deleted| now.saturating_sub(deleted) >= kept)
        })
        .map(|entry| entry.record.id)
        .collect()
}
