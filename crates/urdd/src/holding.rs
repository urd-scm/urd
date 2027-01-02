//! What the server that holds a repository's data does for it, wherever the changes of
//! its record were made: at each start, what a cut left in its folder is settled; a
//! repository whose purge began is closed and its purge finished (see
//! [`crate::lifecycle`]).
//!
//! Each record of the registry names the node of the server that holds its data
//! ([`Record::holder`](crate::registry::Record)): only that server touches the data, and
//! only it finishes a purge, whatever node began it.
//!
//! # Why a crash at any point is safe
//!
//! - A repository of `repos/` with its marker `pending` was being made (see
//!   [`crate::making`]): if the directory holds its record, its making is done, and the
//!   marker goes; if not, the making's transaction never applied, and the repository goes.
//!   Either is idempotent, and the directory is read linearizably first, so a record
//!   written elsewhere is never missed.
//! - A repository of `repos/` with no marker and no record is left as it is, and logged:
//!   its data is never removed on a guess.
//! - A purge's steps are each idempotent, and its record says `purging` until its last
//!   step deleted it (see [`crate::lifecycle`]).

use std::path::Path;

use urd_env::{EntryKind, Env, Fs};

use crate::copies::Copies;
use crate::folder::{self, FolderError, REPOS_DIR, io_at};
use crate::lifecycle;
use crate::registry::{PENDING_FILE, RepoId, exists};

/// Settles what a cut left in the data folder `dir`, whose registry `copies` follows: see
/// the [module documentation](self). The copies are made current first.
///
/// # Errors
///
/// [`FolderError`] if the disk fails, or the directory can't be read.
pub(crate) async fn settle<E: Env>(
    env: &E,
    dir: &Path,
    copies: &Copies,
) -> Result<(), FolderError> {
    copies.sync().await.map_err(|error| FolderError::Invalid {
        file: dir.join(urd_ca::store::CLUSTER_DIR),
        why: error.to_string(),
    })?;
    let (fs, at) = (env.fs().clone(), dir.to_path_buf());
    let found = env.blocking(move || repo_dirs(&fs, &at)).await?;
    for (id, pending) in found {
        let recorded = copies.view(|view| view.record(id)).is_some();
        match (pending, recorded) {
            (true, true) => {
                folder::finish(env, dir, id).await?;
                tracing::info!(id = %id, "made: the marker a cut left removed");
            }
            (true, false) => {
                folder::discard(env, dir, id).await?;
                tracing::warn!(id = %id, "removed a repository whose making was cut short");
            }
            (false, true) => {}
            (false, false) => tracing::warn!(
                id = %id,
                "repos/ holds a repository no record of the registry names: left as it is"
            ),
        }
    }
    let (fs, at) = (env.fs().clone(), dir.to_path_buf());
    env.blocking(move || folder::clear_tmp(&fs, &at)).await
}

/// The ids of the directories of `repos/` in the data folder `dir`, each with whether it
/// holds the marker `pending`, in the order of their ids.
fn repo_dirs<F: Fs>(fs: &F, dir: &Path) -> Result<Vec<(RepoId, bool)>, FolderError> {
    let repos = dir.join(REPOS_DIR);
    let entries = match fs.read_dir(&repos) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_at("list", &repos)(error)),
    };
    let mut found = Vec::new();
    for entry in entries {
        let Some(id) = entry
            .name
            .to_str()
            .and_then(|name| name.parse::<RepoId>().ok())
        else {
            continue;
        };
        if entry.kind != EntryKind::Dir {
            continue;
        }
        let pending = exists(fs, &repos.join(id.to_string()).join(PENDING_FILE))?;
        found.push((id, pending));
    }
    found.sort_unstable();
    Ok(found)
}

/// The repositories this node holds whose purge began, as `copies` holds them.
pub(crate) fn purging(copies: &Copies) -> Vec<RepoId> {
    copies
        .held_here()
        .into_iter()
        .filter(|record| record.purging)
        .map(|record| record.id)
        .collect()
}

/// Finishes the purge of every repository of the data folder `dir` this node holds whose
/// purge began, none of them open: what a command does after it began one, and a start.
///
/// # Errors
///
/// [`lifecycle::LifeError`] for the first purge that fails: the next start finishes it.
pub(crate) async fn finish_purges<E: Env>(
    env: &E,
    dir: &Path,
    copies: &Copies,
) -> Result<(), lifecycle::LifeError> {
    for id in purging(copies) {
        lifecycle::finish_purge(env, dir, copies, id).await?;
    }
    Ok(())
}
