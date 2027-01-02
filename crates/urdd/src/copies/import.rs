//! The import of a data folder's files into its directory, at the first start of a server
//! alone (or of the node of a cluster's authority) with this version: the records of its
//! repositories (`repos/<id>/repo.toml`), its users (`users/<name>.toml`) and its revoked
//! tokens (`revoked`). From then on the directory holds them, and the files are left as
//! they were, read no more, with a `README` beside them that says so.
//!
//! The import writes the registry as the files say, then its mark (`a/imported`), in the
//! last of its transactions; then the folder's own mark, the file `imported`. A folder
//! whose files fit in one transaction (1,024 conditions and writes, 4 MiB) is imported in
//! one; a larger one in several, each conditional on what it read of the registry, the
//! mark in the last.
//!
//! # Why a crash at any point is safe
//!
//! - Nothing but the import writes the registry before its mark: a server serves no call
//!   before its import, and a command imports first.
//! - Each transaction writes what the files say for the keys it covers, conditional on
//!   each key as it read it, and takes away what the files do not hold: a crash between
//!   two leaves a part of the import, which the next start finds and completes, writing
//!   only what differs. Nothing is lost, nothing is doubled: the registry converges to the
//!   files, whatever was written before.
//! - The directory's mark is in the last transaction, with the last keys: a directory
//!   marked holds the whole import, and a start that finds the mark imports nothing.
//! - The folder's mark is written last, once the directory's is, each `README` and the
//!   removal of what an older version left half made before it: a crash before it
//!   imports again at the next start, which finds the directory's mark and writes nothing
//!   there. A folder marked whose directory holds no mark is refused: its registry would
//!   be lost.

use std::collections::BTreeMap;
use std::path::Path;

use urd_env::{Env, Fs};
use urd_meta::{Key, Limits};

use super::stored::{self, IMPORTED};
use super::{ChangeError, Copies, Step, Tx, View};
use crate::folder::{self, FolderError, REPOS_DIR, write_file};
use crate::registry::{Record, Registry, RepoId};
use crate::users::{self, USERS_DIR, UserName};

/// The folder's mark of its import, at its top.
pub(crate) const MARK_FILE: &str = "imported";

/// The note beside the files imported.
pub(crate) const README_FILE: &str = "README";

/// The room a transaction of the import leaves under the directory's limits.
const SLACK: usize = 64;

/// What the files of a data folder hold, as the import takes them.
#[derive(Debug, Default)]
pub(crate) struct Files {
    /// The repositories made, neither being made nor being purged.
    records: Vec<Record>,
    /// Each user, as its entry in the directory: by the ids of its repositories.
    users: Vec<(UserName, Vec<u8>)>,
    /// The ids of the revoked tokens.
    revoked: Vec<Vec<u8>>,
    /// The repositories an older version left being made, or being purged: removed once
    /// imported.
    leftovers: Vec<RepoId>,
}

impl Files {
    /// How many repositories, users and revoked tokens they hold.
    pub(crate) fn counts(&self) -> (usize, usize, usize) {
        (self.records.len(), self.users.len(), self.revoked.len())
    }
}

/// Whether the data folder `dir` was imported: its mark is there.
///
/// # Errors
///
/// [`FolderError::Io`] if the disk fails.
pub(crate) async fn marked<E: Env>(env: &E, dir: &Path) -> Result<bool, FolderError> {
    let (fs, mark) = (env.fs().clone(), dir.join(MARK_FILE));
    env.blocking(move || crate::registry::exists(&fs, &mark))
        .await
}

/// The files of the data folder `dir`, as the import takes them; `None` if the folder was
/// imported already. Converts a folder of before ids first, as a start always did.
///
/// # Errors
///
/// [`FolderError::Io`] if the disk fails; [`FolderError::Invalid`] for a record, a user's
/// file or the list of revoked tokens that does not read, or a name two records hold: the
/// server does not start.
pub(crate) async fn read<E: Env>(env: &E, dir: &Path) -> Result<Option<Files>, FolderError> {
    if marked(env, dir).await? {
        return Ok(None);
    }
    let (reading, at) = (env.clone(), dir.to_path_buf());
    let loaded = env
        .blocking(move || {
            crate::convert::convert(&reading, &at)?;
            Registry::load_now(reading.fs(), &at)
        })
        .await?;
    let revoked = folder::read_revoked(env, dir).await?;
    let (fs, at, registry) = (env.fs().clone(), dir.to_path_buf(), loaded.registry);
    let (records, users) = env
        .blocking(move || {
            let users = read_users(&fs, &at, &registry)?;
            let records = registry.records();
            Ok::<_, FolderError>((records, users))
        })
        .await?;
    let mut leftovers = loaded.pending;
    leftovers.extend(loaded.purging);
    Ok(Some(Files {
        records,
        users,
        revoked: revoked.ids().map(<[u8]>::to_vec).collect(),
        leftovers,
    }))
}

/// Each user of the data folder `dir`, as its entry in the directory, its repositories
/// named by `registry`.
fn read_users<F: Fs>(
    fs: &F,
    dir: &Path,
    registry: &Registry,
) -> Result<Vec<(UserName, Vec<u8>)>, FolderError> {
    let folder = |error: users::UsersError| match error {
        users::UsersError::Folder(error) => error,
        error => FolderError::Invalid {
            file: users::users_dir(dir),
            why: error.to_string(),
        },
    };
    let mut read = Vec::new();
    for name in users::names_in(fs, dir).map_err(folder)? {
        let Some((_, parsed)) = users::read_bytes(fs, dir, &name, registry).map_err(folder)? else {
            continue;
        };
        let user = parsed.map_err(|why| folder(users::unread(dir, &name, why)))?;
        let entry = stored::encode_user(&user, registry).map_err(folder)?;
        read.push((name, entry));
    }
    Ok(read)
}

/// The registry the files say, with the node `node` as the holder of every repository:
/// each key with its value.
fn wanted(files: &Files, node: u64) -> BTreeMap<Key, Vec<u8>> {
    let mut wanted = BTreeMap::new();
    for record in &files.records {
        let record = Record {
            holder: node,
            ..record.clone()
        };
        for (key, named) in stored::names_of(&record) {
            wanted.insert(key, named.encode());
        }
        wanted.insert(
            stored::record_key(record.id),
            stored::encode_record(&record),
        );
    }
    for (name, entry) in &files.users {
        wanted.insert(stored::user_key(name.as_str()), entry.clone());
    }
    for id in &files.revoked {
        wanted.insert(stored::revoked_key(id), stored::encode_revoked(0));
    }
    wanted
}

/// The next transaction of the import, from `view`: the first keys that differ from
/// `wanted`, within the directory's limits, and the mark if every key left fits. Gives
/// whether it holds the mark.
fn next(view: &View<'_>, wanted: &BTreeMap<Key, Vec<u8>>, when: u64) -> (Tx, bool) {
    let limits = Limits::default();
    let (max_ops, max_bytes) = (
        limits.max_ops - SLACK,
        limits.max_txn_bytes - limits.max_value_len,
    );
    let mut tx = Tx::new();
    let stale = view
        .entries()
        .iter()
        .filter(|(key, _)| key.as_slice() != IMPORTED && !wanted.contains_key(*key))
        .map(|(key, _)| key.clone());
    let changed = wanted
        .iter()
        .filter(|(key, value)| view.entry(key).is_none_or(|entry| entry.value != **value));
    let mut whole = true;
    for (key, value) in changed {
        if tx.ops() + 2 > max_ops || tx.bytes() + key.len() + value.len() > max_bytes {
            whole = false;
            break;
        }
        tx.put(view, key.clone(), value.clone());
    }
    if whole {
        for key in stale {
            if tx.ops() + 2 > max_ops {
                whole = false;
                break;
            }
            tx.delete(view, key);
        }
    }
    if whole && tx.ops() + 2 <= max_ops {
        tx.put(view, IMPORTED.to_vec(), stored::encode_imported(when));
        return (tx, true);
    }
    (tx, false)
}

/// Why the import failed.
#[derive(Debug)]
pub(crate) enum ImportError {
    /// The folder says it was imported, and the directory holds no import.
    Lost,
    /// The directory could not be read or written.
    Directory(String),
    /// The disk failed.
    Folder(FolderError),
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Lost => f.write_str(
                "the data folder says its repositories, users and revoked tokens were imported \
                 into its directory, and the directory holds none: was cluster/directory \
                 removed? Put it back; the server does not start without it",
            ),
            Self::Directory(why) => write!(f, "can't import the folder's files: {why}"),
            Self::Folder(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ImportError {}

impl From<FolderError> for ImportError {
    fn from(error: FolderError) -> Self {
        Self::Folder(error)
    }
}

/// Imports `files`, the files of the data folder `dir`, into the directory of `copies`;
/// or, with no files (the folder marked), checks that the directory holds the import.
/// See the [module documentation](self).
///
/// # Errors
///
/// [`ImportError`]: the server does not start.
pub(crate) async fn import<E: Env>(
    env: &E,
    dir: &Path,
    copies: &Copies,
    files: Option<Files>,
) -> Result<(), ImportError> {
    copies
        .sync()
        .await
        .map_err(|error| ImportError::Directory(error.to_string()))?;
    let Some(files) = files else {
        return if copies.imported() {
            Ok(())
        } else {
            Err(ImportError::Lost)
        };
    };
    if !copies.imported() {
        write(env, copies, &files).await?;
    }
    finish(env, dir, &files).await
}

/// Writes the registry `files` say in the directory of `copies`, then its mark.
async fn write<E: Env>(env: &E, copies: &Copies, files: &Files) -> Result<(), ImportError> {
    let wanted = wanted(files, copies.node());
    let when = users::seconds(env);
    let mut transactions = 0;
    loop {
        let marked = copies
            .change(|view| {
                if view.entry(IMPORTED).is_some() {
                    return Step::Done(true);
                }
                let (tx, marked) = next(view, &wanted, when);
                Step::<bool, ()>::Write(tx, marked)
            })
            .await
            .map_err(|error| match error {
                ChangeError::Refused(()) => ImportError::Directory("refused".to_owned()),
                ChangeError::Failed(why) => ImportError::Directory(why),
            })?;
        transactions += 1;
        if marked {
            break;
        }
    }
    let (repos, users, revoked) = files.counts();
    tracing::info!(
        target: "urdd::copies",
        repos,
        users,
        revoked,
        transactions,
        "imported the folder's repositories, users and revoked tokens into its directory: \
         their files are read no more"
    );
    Ok(())
}

/// Finishes the import of `files` in the data folder `dir`, once the directory holds it:
/// a `README` beside the files, what an older version left half made removed, then the
/// folder's mark.
async fn finish<E: Env>(env: &E, dir: &Path, files: &Files) -> Result<(), ImportError> {
    let (fs, at, leftovers) = (env.fs().clone(), dir.to_path_buf(), files.leftovers.clone());
    let when = users::seconds(env);
    env.blocking(move || {
        for (folder, note) in [(REPOS_DIR, REPOS_NOTE), (USERS_DIR, USERS_NOTE)] {
            let folder = at.join(folder);
            if crate::registry::exists(&fs, &folder)? {
                write_file(&fs, &folder.join(README_FILE), note.as_bytes())?;
            }
        }
        for id in leftovers {
            folder::discard_now(&fs, &at, id)?;
            tracing::warn!(target: "urdd::copies", id = %id, "removed a repository an older version left being made or purged");
        }
        let mark = format!("{MARK_NOTE}imported = {when}\n");
        write_file(&fs, &at.join(MARK_FILE), mark.as_bytes())
    })
    .await?;
    Ok(())
}

/// The note of the folder's mark.
const MARK_NOTE: &str = "# The repositories' records (repos/<id>/repo.toml), the users (users/) and the\n\
# revoked tokens (revoked) of this folder were imported into its directory\n\
# (cluster/directory), which holds them from then on: their files are read no more.\n\
# Change them with the commands of urdd: urdd repo, urdd user, urdd token revoke.\n";

/// The note beside the records.
const REPOS_NOTE: &str = "The record of each repository here (repo.toml) was imported into the server's\n\
directory (cluster/directory), which holds it from then on: it is read no more,\n\
and a change to it changes nothing. Rename, delete, restore and purge a\n\
repository with `urdd repo`.\n";

/// The note beside the users.
const USERS_NOTE: &str = "The users here were imported into the server's directory (cluster/directory),\n\
which holds them from then on: their files are read no more, and a change to one\n\
changes nothing. Change a user with `urdd user`.\n";
