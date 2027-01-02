//! The commands of `urdd repo`, `urdd user` and `urdd token revoke`: through the admin
//! service of the server that holds the data folder, or, if none does, on the folder's
//! directory ([`crate::alone`]), which only a server alone's folder allows.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use connectrpc::ConnectError;
use urd_auth::{Op, Repos as Scope};
use urd_env::Env;

use super::{
    AdminClient, AdminError, COMMAND_TTL, COMMAND_USER, by_program, listed, names, people,
};
use crate::alone::{Alone, AloneError};
use crate::copies::ChangeError;
use crate::folder::{self, CreateError, FolderError};
use crate::holding;
use crate::lifecycle::{self, LifeError};
use crate::making::{self, MakeError};
use crate::names::RepoName;
use crate::registry::{Registry, RepoId};
use crate::roster::Roster;
use crate::tokens::{self, MintError};

/// Who did what a command asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Done {
    /// The server that holds the data folder, through its admin service.
    ByServer,
    /// The command, on the data folder: no server held it.
    OnFolder,
}

/// Why a command failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum CommandError {
    /// The name is not one.
    InvalidName(crate::InvalidRepoName),
    /// The data folder could not be used.
    Folder(FolderError),
    /// The repository could not be made.
    Create(CreateError),
    /// A server holds the folder, but wrote no address of its admin service, even after a
    /// wait.
    NoAddress {
        /// The data folder.
        dir: PathBuf,
    },
    /// The server's admin service failed.
    Admin(AdminError),
    /// The command could not mint its token for the server.
    Mint(MintError),
    /// The disk failed.
    Io(io::Error),
    /// No server holds the folder, which is a node of a cluster: its registry is the
    /// cluster's, changed through a running node.
    InCluster {
        /// The data folder.
        dir: PathBuf,
    },
    /// The folder's directory failed.
    Directory(String),
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(why) => write!(f, "{why}"),
            Self::Folder(error) => write!(f, "{error}"),
            Self::Create(error) => write!(f, "{error}"),
            Self::NoAddress { dir } => write!(
                f,
                "a server holds {}, but its {} file gives no address",
                dir.display(),
                folder::SERVING_FILE
            ),
            Self::Admin(error) => write!(f, "the server refused: {error}"),
            Self::Mint(error) => write!(f, "can't make a token for the server: {error}"),
            Self::Io(error) => write!(f, "{error}"),
            Self::InCluster { dir } => write!(
                f,
                "no server runs on {}, a node of a cluster, whose registry is the cluster's: \
                 start its server and run the command again, or run it on another running \
                 node of the cluster",
                dir.display()
            ),
            Self::Directory(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for CommandError {}

/// How long a command waits for the address of a server that holds the data folder, or
/// for the folder's lock: a server takes the lock, binds its listeners, then writes their
/// addresses, so a command that comes in between finds the lock held and no address yet;
/// and another command holds the lock while it changes the folder's directory.
const SERVING_WAIT: Duration = Duration::from_secs(10);

/// How often a command looks again for that address while it waits.
const SERVING_POLL: Duration = Duration::from_millis(20);

/// The admin service of the server that holds the data folder `dir`, if one holds it, with
/// a token of a few minutes minted for it; or the folder's lock, held, if none does.
///
/// A server that holds the lock but has not written its address yet is waited for, up to
/// [`SERVING_WAIT`]; the lock is tried again meanwhile, in case the server stops.
pub(crate) async fn server_or_lock<E: Env>(
    env: &E,
    dir: &Path,
) -> Result<Result<AdminClient, urd_env::LockOf<E>>, CommandError> {
    let deadline = tokio::time::Instant::now() + SERVING_WAIT;
    loop {
        if let Some(lock) = folder::try_lock(env, dir)
            .await
            .map_err(CommandError::Folder)?
        {
            return Ok(Err(lock));
        }
        if let Some(address) = folder::read_admin(env, dir)
            .await
            .map_err(CommandError::Folder)?
        {
            let token = tokens::mint(env, dir, COMMAND_USER, &Scope::All, Op::Admin, COMMAND_TTL)
                .await
                .map_err(CommandError::Mint)?;
            let client = AdminClient::new(env, &address).map_err(CommandError::Admin)?;
            return Ok(Ok(client.with_token(&token)));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(CommandError::NoAddress {
                dir: dir.to_path_buf(),
            });
        }
        tokio::time::sleep(SERVING_POLL).await;
    }
}

/// What a command reaches: the server that holds the data folder, or the folder's
/// directory, opened, if none does.
#[allow(
    clippy::large_enum_variant,
    reason = "one is made per command, and moved once"
)]
pub(crate) enum Reached<E: Env> {
    /// The admin service of the server.
    Server(AdminClient),
    /// The directory of the folder of a server alone, whose lock the command holds.
    Alone(Alone<E>),
}

/// What a command on the data folder `dir` reaches: see [`Reached`].
///
/// # Errors
///
/// [`CommandError::InCluster`] if no server holds the folder of a node of a cluster; the
/// errors of [`server_or_lock`] and [`Alone::open`].
pub(crate) async fn reach<E: Env>(env: &E, dir: &Path) -> Result<Reached<E>, CommandError> {
    match server_or_lock(env, dir).await? {
        Ok(client) => Ok(Reached::Server(client)),
        Err(lock) => match Box::pin(Alone::open(env, dir, lock)).await {
            Ok(alone) => Ok(Reached::Alone(alone)),
            Err(AloneError::InCluster) => Err(CommandError::InCluster {
                dir: dir.to_path_buf(),
            }),
            Err(AloneError::Folder(error)) => Err(CommandError::Folder(error)),
            Err(AloneError::Directory(why)) => Err(CommandError::Directory(why)),
        },
    }
}

/// Closes the directory `alone` a command opened.
///
/// # Errors
///
/// [`CommandError::Directory`] if it fails to close.
pub(crate) async fn closed<E: Env>(alone: Alone<E>) -> Result<(), CommandError> {
    alone
        .close()
        .await
        .map_err(|error| CommandError::Directory(error.to_string()))
}

/// Runs `command` on the directory `alone`, then closes it: what `command` gave, or the
/// first failure.
async fn on_alone<E: Env, T>(
    alone: Alone<E>,
    command: impl AsyncFnOnce(&Alone<E>) -> Result<T, CommandError>,
) -> Result<T, CommandError> {
    let done = command(&alone).await;
    let closing = closed(alone).await;
    let done = done?;
    closing.map(|()| done)
}

/// The table of the repositories of the data folder `dir`, live and in the trash, from the
/// server that holds it, or from the folder's directory if none does.
///
/// # Errors
///
/// [`CommandError`].
pub(crate) async fn registry<E: Env>(env: &E, dir: &Path) -> Result<Registry, CommandError> {
    match reach(env, dir).await? {
        Reached::Server(client) => client.registry().await.map_err(CommandError::Admin),
        Reached::Alone(alone) => {
            on_alone(alone, async |alone| {
                let registry = Registry::default();
                registry.update(alone.copies().registry().records(), Vec::new());
                Ok(registry)
            })
            .await
        }
    }
}

/// The users of the data folder `dir`, with the table of its repositories, as the server
/// that holds it holds them, or the folder's directory if none does.
///
/// # Errors
///
/// [`CommandError`].
pub(crate) async fn roster<E: Env>(env: &E, dir: &Path) -> Result<Arc<Roster>, CommandError> {
    match reach(env, dir).await? {
        Reached::Server(client) => {
            let registry = Arc::new(client.registry().await.map_err(CommandError::Admin)?);
            let roster = Roster::new(registry);
            let mut users = Vec::new();
            for name in client.users().await.map_err(CommandError::Admin)? {
                let user = client.user(&name).await.map_err(|error| error.message);
                users.push((name, user));
            }
            roster.replace(users);
            Ok(roster)
        }
        Reached::Alone(alone) => {
            on_alone(alone, async |alone| {
                let copies = alone.copies();
                let registry = Arc::new(Registry::default());
                registry.update(copies.registry().records(), Vec::new());
                let roster = Roster::new(registry);
                let users = copies
                    .roster()
                    .names()
                    .into_iter()
                    .filter_map(|name| copies.roster().user(&name).map(|user| (name, user)))
                    .collect();
                roster.replace(users);
                Ok(roster)
            })
            .await
        }
    }
}

/// `urdd repo create`: makes the repository `name` in the data folder `dir`, through the
/// server that holds it, or on the folder's directory if none does.
///
/// # Errors
///
/// [`CommandError`].
pub async fn create<E: Env>(env: &E, dir: &Path, name: &str) -> Result<Done, CommandError> {
    let name = RepoName::new(name).map_err(CommandError::InvalidName)?;
    match reach(env, dir).await? {
        Reached::Server(client) => {
            client
                .create(name.as_str())
                .await
                .map_err(CommandError::Admin)?;
            Ok(Done::ByServer)
        }
        Reached::Alone(alone) => {
            let wanted = name.as_str().to_owned();
            on_alone(alone, async |alone| {
                let made =
                    making::make(alone.env(), alone.dir(), alone.copies(), &by_program(name)).await;
                made.map_err(|error| match error {
                    MakeError::Folder(error) => CommandError::Folder(error),
                    MakeError::Exists { .. } => {
                        CommandError::Create(CreateError::Exists { name: wanted })
                    }
                    error => CommandError::Create(CreateError::Failed {
                        why: error.to_string(),
                    }),
                })
            })
            .await?;
            Ok(Done::OnFolder)
        }
    }
}

/// `urdd repo list`: the names of the repositories of the data folder `dir`, from the
/// server that holds it, or from the folder's directory if none does.
///
/// # Errors
///
/// [`CommandError`].
pub async fn list<E: Env>(env: &E, dir: &Path) -> Result<(Vec<String>, Done), CommandError> {
    match reach(env, dir).await? {
        Reached::Server(client) => Ok((
            client.list().await.map_err(CommandError::Admin)?,
            Done::ByServer,
        )),
        Reached::Alone(alone) => {
            let names = on_alone(alone, async |alone| {
                Ok(names(alone.copies().registry(), None, usize::MAX).0)
            })
            .await?;
            Ok((names, Done::OnFolder))
        }
    }
}

/// A repository of the trash, as `urdd repo list --trashed` gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trashed {
    /// Its name.
    pub name: String,
    /// Its id.
    pub id: String,
    /// The names it had, the newest first.
    pub old_names: Vec<String>,
    /// When it was deleted, in seconds since 1970.
    pub deleted: u64,
    /// When the server purges it, in seconds since 1970.
    pub purged: u64,
}

/// The failure of a command for `error`.
fn life_failed(error: LifeError) -> CommandError {
    CommandError::Admin(AdminError::from(match error {
        LifeError::NotFound => ConnectError::not_found("no such repository"),
        LifeError::Taken(id) => {
            ConnectError::already_exists(format!("another repository, {id}, holds the name"))
        }
        LifeError::Failed(why) => ConnectError::unavailable(why),
    }))
}

/// The id of the repository `name` of `registry`: live, by its name or an old name; or in
/// the trash too if `trashed`.
fn id_in(registry: &Registry, name: &str, trashed: bool) -> Result<RepoId, LifeError> {
    let trash = trashed.then(|| registry.trashed(name)).flatten();
    trash
        .or_else(|| registry.resolve(name))
        .map(|entry| entry.record.id)
        .ok_or(LifeError::NotFound)
}

/// `urdd repo rename`: renames the live repository `name` of the data folder `dir` `to`,
/// through the server that holds it, or on the folder's directory if none does
/// (`lifecycle::rename`).
///
/// # Errors
///
/// [`CommandError`].
pub async fn rename<E: Env>(
    env: &E,
    dir: &Path,
    name: &str,
    to: &str,
) -> Result<Done, CommandError> {
    let to = RepoName::new(to).map_err(CommandError::InvalidName)?;
    match reach(env, dir).await? {
        Reached::Server(client) => {
            client
                .rename(name, to.as_str())
                .await
                .map_err(CommandError::Admin)?;
            Ok(Done::ByServer)
        }
        Reached::Alone(alone) => {
            on_alone(alone, async |alone| {
                let copies = alone.copies();
                let id = id_in(copies.registry(), name, false).map_err(life_failed)?;
                lifecycle::rename(copies, id, &to)
                    .await
                    .map_err(life_failed)
            })
            .await?;
            Ok(Done::OnFolder)
        }
    }
}

/// `urdd repo delete`: deletes the live repository `name` of the data folder `dir` to the
/// trash, through the server that holds it, or on the folder's directory if none does
/// (`lifecycle::delete`).
///
/// # Errors
///
/// [`CommandError`].
pub async fn delete<E: Env>(env: &E, dir: &Path, name: &str) -> Result<Done, CommandError> {
    match reach(env, dir).await? {
        Reached::Server(client) => {
            client.delete(name).await.map_err(CommandError::Admin)?;
            Ok(Done::ByServer)
        }
        Reached::Alone(alone) => {
            on_alone(alone, async |alone| {
                let copies = alone.copies();
                let id = id_in(copies.registry(), name, false).map_err(life_failed)?;
                let now = crate::users::seconds(alone.env());
                lifecycle::delete(copies, id, now)
                    .await
                    .map_err(life_failed)
            })
            .await?;
            Ok(Done::OnFolder)
        }
    }
}

/// `urdd repo restore`: restores the repository `name` of the data folder `dir` from the
/// trash, through the server that holds it, or on the folder's directory if none does
/// (`lifecycle::restore`).
///
/// # Errors
///
/// [`CommandError`].
pub async fn restore<E: Env>(env: &E, dir: &Path, name: &str) -> Result<Done, CommandError> {
    match reach(env, dir).await? {
        Reached::Server(client) => {
            client.restore(name).await.map_err(CommandError::Admin)?;
            Ok(Done::ByServer)
        }
        Reached::Alone(alone) => {
            on_alone(alone, async |alone| {
                let copies = alone.copies();
                let id = id_in(copies.registry(), name, true).map_err(life_failed)?;
                lifecycle::restore(copies, id).await.map_err(life_failed)
            })
            .await?;
            Ok(Done::OnFolder)
        }
    }
}

/// `urdd repo purge`: purges the repository `name` of the data folder `dir`, live or in
/// the trash, for good, through the server that holds it, or on the folder's directory if
/// none does: there, the whole purge before the command returns (`lifecycle::begin_purge`,
/// then `lifecycle::finish_purge`).
///
/// # Errors
///
/// [`CommandError`].
pub async fn purge<E: Env>(env: &E, dir: &Path, name: &str) -> Result<Done, CommandError> {
    match reach(env, dir).await? {
        Reached::Server(client) => {
            client.purge(name).await.map_err(CommandError::Admin)?;
            Ok(Done::ByServer)
        }
        Reached::Alone(alone) => {
            on_alone(alone, async |alone| {
                let copies = alone.copies();
                let id = id_in(copies.registry(), name, true).map_err(life_failed)?;
                lifecycle::begin_purge(copies, id)
                    .await
                    .map_err(life_failed)?;
                holding::finish_purges(alone.env(), alone.dir(), copies)
                    .await
                    .map_err(life_failed)
            })
            .await?;
            Ok(Done::OnFolder)
        }
    }
}

/// `urdd repo list --trashed`: the repositories in the trash of the data folder `dir`, in
/// the order of names, from the server that holds it, or from the folder's directory if
/// none does.
///
/// # Errors
///
/// [`CommandError`].
pub async fn list_trashed<E: Env>(
    env: &E,
    dir: &Path,
) -> Result<(Vec<Trashed>, Done), CommandError> {
    match reach(env, dir).await? {
        Reached::Server(client) => Ok((
            client.list_trashed().await.map_err(CommandError::Admin)?,
            Done::ByServer,
        )),
        Reached::Alone(alone) => {
            let config = folder::read_config(env, dir).await;
            let trashed = on_alone(alone, async |alone| {
                let days = config.map_err(CommandError::Folder)?.trash.days;
                let registry = alone.copies().registry();
                let (page, _) = registry.list((None, usize::MAX), true, |_| true);
                Ok(page
                    .iter()
                    .map(|entry| {
                        let repo = listed(&entry.record, days);
                        Trashed {
                            name: repo.name,
                            id: repo.id,
                            old_names: repo.old_names,
                            deleted: u64::try_from(repo.deleted).unwrap_or_default(),
                            purged: u64::try_from(repo.purged).unwrap_or_default(),
                        }
                    })
                    .collect())
            })
            .await?;
            Ok((trashed, Done::OnFolder))
        }
    }
}

/// `urdd token revoke`: revokes the tokens of the ids `ids`, in hexadecimal, as `urdd
/// token mint` prints them, which expire at `expires`, in seconds since 1970 (0 if
/// unknown, kept for ever), through the server that holds the data folder `dir`, or on the
/// folder's directory if none does. Gives how many were not revoked before, and who did it.
///
/// # Errors
///
/// [`CommandError`]; `invalid_argument` for an id that is none.
pub async fn revoke<E: Env>(
    env: &E,
    dir: &Path,
    ids: &[String],
    expires: u64,
) -> Result<(u32, Done), CommandError> {
    let bytes =
        people::revoked_ids(ids).map_err(|error| CommandError::Admin(AdminError::from(error)))?;
    match reach(env, dir).await? {
        Reached::Server(client) => Ok((
            client
                .revoke(ids, expires)
                .await
                .map_err(CommandError::Admin)?,
            Done::ByServer,
        )),
        Reached::Alone(alone) => {
            let revoked = on_alone(alone, async |alone| {
                people::revoke(alone.copies(), &bytes, expires)
                    .await
                    .map_err(|error| match error {
                        ChangeError::Refused(never) => match never {},
                        ChangeError::Failed(why) => CommandError::Directory(why),
                    })
            })
            .await?;
            Ok((revoked, Done::OnFolder))
        }
    }
}
