//! What an older version wrote in a data folder, before its registry was in its directory:
//! a repository's stores with its record beside them, `repos/<id>/repo.toml`; and what the
//! import of such a folder leaves in its directory. For the tests of the import
//! ([`crate::copies::import`]); nothing of this version writes such a folder.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use urd_env::Env;

use crate::admin::{self, Reached};
use crate::copies::stored::IMPORTED;
use crate::folder::{self, FolderError};
use crate::registry::{RECORD_FILE, Record};

/// Makes the repository of `record` in the data folder `dir`, as an older version made it:
/// its stores in `repos/<id>/`, with its record, the node of its holder left out.
///
/// # Errors
///
/// [`FolderError`] if the disk or a store fails.
#[doc(hidden)]
pub async fn repo<E: Env>(env: &E, dir: &Path, record: &Record) -> Result<(), FolderError> {
    folder::create(env, dir, record.id)
        .await
        .map_err(|error| FolderError::Invalid {
            file: folder::repo_dir(dir, record.id),
            why: error.to_string(),
        })?;
    folder::enter(env, dir, record.id).await?;
    let (fs, at) = (env.fs().clone(), folder::repo_dir(dir, record.id));
    let text = Record {
        holder: 0,
        ..record.clone()
    }
    .to_toml();
    env.blocking(move || folder::write_file(&fs, &at.join(RECORD_FILE), text.as_bytes()))
        .await?;
    folder::finish(env, dir, record.id).await
}

/// Every entry of the registry in the directory of the data folder `dir`, of a server
/// alone that no server holds, its import done if it was not: each key and value, but the
/// mark of the import, which holds its time.
///
/// # Errors
///
/// A text that says why if a server holds the folder, or it can't be opened.
#[doc(hidden)]
pub async fn registry<E: Env>(env: &E, dir: &Path) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, String> {
    match admin::reach(env, dir)
        .await
        .map_err(|error| error.to_string())?
    {
        Reached::Server(_) => Err("a server holds the folder".to_owned()),
        Reached::Alone(alone) => {
            let entries = alone.copies().view(|view| {
                view.entries()
                    .iter()
                    .filter(|(key, _)| key.as_slice() != IMPORTED)
                    .map(|(key, entry)| (key.clone(), entry.value.clone()))
                    .collect()
            });
            admin::closed(alone)
                .await
                .map_err(|error| error.to_string())?;
            Ok(entries)
        }
    }
}

/// Deletes the live repository `name` of the data folder `dir`, of a server alone that no
/// server holds, as if `ago` before now: for the tests of the sweep of the trash, which
/// can't wait the days the trash keeps a repository.
///
/// # Errors
///
/// A text that says why if a server holds the folder, it can't be opened, or it holds no
/// such repository.
#[doc(hidden)]
pub async fn delete_ago<E: Env>(
    env: &E,
    dir: &Path,
    name: &str,
    ago: Duration,
) -> Result<(), String> {
    match admin::reach(env, dir)
        .await
        .map_err(|error| error.to_string())?
    {
        Reached::Server(_) => Err("a server holds the folder".to_owned()),
        Reached::Alone(alone) => {
            let when = crate::users::seconds(env).saturating_sub(ago.as_secs());
            let deleted = match alone.copies().registry().get(name) {
                Some(entry) => crate::lifecycle::delete(alone.copies(), entry.record.id, when)
                    .await
                    .map(drop)
                    .map_err(|error| error.to_string()),
                None => Err(format!("no repository named {name:?}")),
            };
            admin::closed(alone)
                .await
                .map_err(|error| error.to_string())?;
            deleted
        }
    }
}
