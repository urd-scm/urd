//! The changes of the users: each one transaction of the directory, made from the copies
//! of the server that makes it ([`crate::copies`]); and the commands of `urdd user`, which
//! make them through the server that holds the data folder, or on the folder's directory
//! when none does ([`crate::admin`]).

use std::collections::BTreeSet;
use std::path::Path;

use urd_auth::Op;
use urd_auth::ssh::KeyLine;
use urd_env::Env;

use super::{Access, User, UserKey, UserName, UsersError, check_repo, check_scope, seconds};
use crate::admin::{self, Reached};
use crate::copies::{ChangeError, Copies, Step, Tx, stored};

/// Changes the user `name` through `copies`: `change` is given the user as the copy holds
/// it, or `None`, and gives the user to write and what to answer. The transaction is
/// marked as taking rights away if the user written reaches less than the one read.
///
/// # Errors
///
/// The error of `change`, from a copy read linearizably; [`UsersError::Invalid`] if the
/// user names a repository the registry does not hold; [`UsersError::Failed`] if the
/// directory fails, or the user's entry does not read.
pub(crate) async fn change_in<T, C>(
    copies: &Copies,
    name: &UserName,
    change: C,
) -> Result<T, UsersError>
where
    C: Fn(Option<User>) -> Result<(User, T), UsersError>,
{
    let key = stored::user_key(name.as_str());
    let changed = copies
        .change(|view| {
            let old = match view.user(name.as_str()) {
                None => None,
                Some(Ok(user)) => Some(user),
                Some(Err(why)) => {
                    return Step::Refuse(UsersError::Failed(format!(
                        "the entry of the user {name} does not read: {why}"
                    )));
                }
            };
            let (new, answer) = match change(old.clone()) {
                Ok(changed) => changed,
                Err(error) => return Step::Refuse(error),
            };
            let value = match stored::encode_user(&new, view.registry()) {
                Ok(value) => value,
                Err(error) => return Step::Refuse(error),
            };
            let mut tx = Tx::new();
            tx.put(view, key.clone(), value);
            if old.is_some_and(|old| !reaches_all_of(&new, &old)) {
                tx.removes();
            }
            Step::Write(tx, answer)
        })
        .await;
    changed.map_err(|error| match error {
        ChangeError::Refused(error) => error,
        ChangeError::Failed(why) => UsersError::Failed(why),
    })
}

/// Whether `new` reaches all that `old` reaches: every grant at least as high, every
/// repository of the users right, and every key, as far.
pub(crate) fn reaches_all_of(new: &User, old: &User) -> bool {
    let grants = old
        .grants
        .iter()
        .all(|(repo, op)| new.grants.get(repo).is_some_and(|new| new.allows(*op)));
    let users = old.users.is_subset(&new.users);
    let keys = old.keys.iter().all(|key| {
        let fingerprint = key.line.key.fingerprint();
        new.keys
            .iter()
            .any(|new| new.line.key.fingerprint() == fingerprint && new.reaches_as_far_as(key))
    });
    grants && users && keys
}

/// Makes the user `name`, with no key and no grant, as `by`, through `copies`.
///
/// # Errors
///
/// [`UsersError::Invalid`] for a name that is none; [`UsersError::Exists`] if the user is
/// there; the errors of [`change_in`].
pub(crate) async fn add_in(copies: &Copies, name: &str, by: &str) -> Result<User, UsersError> {
    let name = UserName::new(name)?;
    let made = change_in(copies, &name, |user| {
        if user.is_some() {
            return Err(UsersError::Exists(format!(
                "the user {name} is there already"
            )));
        }
        let user = User::new(name.clone());
        Ok((user.clone(), user))
    })
    .await?;
    tracing::info!(target: "urdd::users", by, user = %name, "made the user");
    Ok(made)
}

/// The key of the line `line` of `authorized_keys`, with the scope `scope` and the cap
/// `max_op`, added by `by` at `added`.
///
/// # Errors
///
/// [`UsersError::Invalid`] if the line is no key of a type accepted, or the scope is not
/// valid.
pub(crate) fn key_of(
    line: &str,
    scope: BTreeSet<String>,
    max_op: Option<Op>,
    by: &str,
    added: u64,
) -> Result<UserKey, UsersError> {
    let line: KeyLine = line.parse().map_err(|error: urd_auth::ssh::SshError| {
        UsersError::Invalid(format!("{}: {error}", error.code()))
    })?;
    check_scope(&scope)?;
    Ok(UserKey {
        line,
        scope,
        max_op,
        added_by: by.to_owned(),
        added,
    })
}

/// Adds `key` to the user `name`, through `copies`.
///
/// # Errors
///
/// [`UsersError::NoUser`]; the errors of [`User::add_key`] and [`change_in`].
pub(crate) async fn add_key_in(
    copies: &Copies,
    name: &str,
    key: UserKey,
) -> Result<UserKey, UsersError> {
    let name = UserName::new(name)?;
    let fingerprint = key.line.key.fingerprint();
    let by = key.added_by.clone();
    let added = change_in(copies, &name, |user| {
        let mut user = user.ok_or_else(|| UsersError::NoUser(name.as_str().to_owned()))?;
        user.add_key(key.clone())?;
        Ok((user, key.clone()))
    })
    .await?;
    tracing::info!(
        target: "urdd::users",
        by,
        user = %name,
        key = %fingerprint,
        scope = ?added.scope,
        max_op = added.max_op.map(Op::as_str),
        "added a key"
    );
    Ok(added)
}

/// Removes the key of the fingerprint `fingerprint` from the user `name`, as `by`, through
/// `copies`: answered once every node serving calls holds the change.
///
/// # Errors
///
/// [`UsersError::NoUser`]; [`UsersError::NoKey`]; the errors of [`change_in`].
pub(crate) async fn remove_key_in(
    copies: &Copies,
    name: &str,
    fingerprint: &str,
    by: &str,
) -> Result<UserKey, UsersError> {
    let name = UserName::new(name)?;
    let removed = change_in(copies, &name, |user| {
        let mut user = user.ok_or_else(|| UsersError::NoUser(name.as_str().to_owned()))?;
        let removed = user.remove_key(fingerprint)?;
        Ok((user, removed))
    })
    .await?;
    tracing::info!(target: "urdd::users", by, user = %name, key = fingerprint, "removed a key");
    Ok(removed)
}

/// Gives the user `name` `access` on `repo`, as `by`, through `copies`: answered once every
/// node serving calls holds the change, if it takes rights away.
///
/// # Errors
///
/// [`UsersError::NoUser`]; the errors of [`User::set`] and [`change_in`].
pub(crate) async fn grant_in(
    copies: &Copies,
    name: &str,
    repo: &str,
    access: Access,
    by: &str,
) -> Result<User, UsersError> {
    let name = UserName::new(name)?;
    check_repo(repo)?;
    let changed = change_in(copies, &name, |user| {
        let mut user = user.ok_or_else(|| UsersError::NoUser(name.as_str().to_owned()))?;
        user.set(repo, access)?;
        Ok((user.clone(), user))
    })
    .await?;
    tracing::info!(target: "urdd::users", by, user = %name, repo, grant = %access, "granted");
    Ok(changed)
}

/// Each user's entry of the data folder `dir`, of a server alone that no server holds, as
/// the directory stores it: for the tests that check what names a repository.
///
/// # Errors
///
/// [`UsersError::Failed`] if a server holds the folder, or the directory fails.
#[doc(hidden)]
pub async fn stored<E: Env>(
    env: &E,
    dir: &Path,
) -> Result<std::collections::BTreeMap<String, String>, UsersError> {
    match admin::reach(env, dir).await.map_err(failed)? {
        Reached::Server(_) => Err(UsersError::Failed(
            "a server holds the folder: its entries are read with no server".to_owned(),
        )),
        Reached::Alone(alone) => {
            let entries = alone.copies().view(|view| {
                view.users()
                    .filter_map(|(key, entry)| {
                        let name = stored::user_of_key(key).ok()?;
                        let text = String::from_utf8_lossy(&entry.value).into_owned();
                        Some((name.as_str().to_owned(), text))
                    })
                    .collect()
            });
            admin::closed(alone).await.map_err(failed)?;
            Ok(entries)
        }
    }
}

/// The failure of a command for `error`.
fn failed(error: admin::CommandError) -> UsersError {
    match error {
        admin::CommandError::Folder(error) => UsersError::Folder(error),
        admin::CommandError::Admin(error) => admin::users_refused(error),
        error => UsersError::Failed(error.to_string()),
    }
}

/// `urdd user show`: the user `name` of the data folder `dir`, through the server that
/// holds it, or on the folder's directory if none does; `None` if there is none.
///
/// # Errors
///
/// [`UsersError::Folder`] if the folder can't be read; [`UsersError::Failed`] if the
/// server or the directory fails, or the user's entry does not read.
pub async fn read<E: Env>(
    env: &E,
    dir: &Path,
    name: &UserName,
) -> Result<Option<User>, UsersError> {
    match admin::reach(env, dir).await.map_err(failed)? {
        Reached::Server(client) => match client.user(name.as_str()).await {
            Ok(user) => Ok(Some(user)),
            Err(error) if error.code == connectrpc::ErrorCode::NotFound => Ok(None),
            Err(error) => Err(admin::users_refused(error)),
        },
        Reached::Alone(alone) => {
            let user = alone.copies().user(name).await;
            admin::closed(alone).await.map_err(failed)?;
            user.map_err(|error| UsersError::Failed(error.to_string()))
        }
    }
}

/// `urdd user list`: the names of the users of the data folder `dir`, in order, through
/// the server that holds it, or on the folder's directory if none does.
///
/// # Errors
///
/// As [`read`].
pub async fn list<E: Env>(env: &E, dir: &Path) -> Result<Vec<String>, UsersError> {
    match admin::reach(env, dir).await.map_err(failed)? {
        Reached::Server(client) => client.users().await.map_err(admin::users_refused),
        Reached::Alone(alone) => {
            let names = alone.copies().roster().names();
            admin::closed(alone).await.map_err(failed)?;
            Ok(names)
        }
    }
}

/// `urdd user add`: makes the user `name` of the data folder `dir`, with no key and no
/// grant, as `by`, through the server that holds it, or on the folder's directory if none
/// does.
///
/// # Errors
///
/// As [`add_in`]; and as [`read`].
pub async fn add<E: Env>(env: &E, dir: &Path, name: &str, by: &str) -> Result<User, UsersError> {
    UserName::new(name)?;
    match admin::reach(env, dir).await.map_err(failed)? {
        Reached::Server(client) => client
            .add_user(name, by)
            .await
            .map_err(admin::users_refused),
        Reached::Alone(alone) => {
            let made = add_in(alone.copies(), name, by).await;
            admin::closed(alone).await.map_err(failed)?;
            made
        }
    }
}

/// `urdd user add-key`: adds the key of the line `line` of `authorized_keys` to the user
/// `name` of the data folder `dir`, with the scope `scope` and the cap `max_op`, as `by`,
/// through the server that holds it, or on the folder's directory if none does.
///
/// # Errors
///
/// As [`key_of`] and [`add_key_in`]; and as [`read`].
pub async fn add_key<E: Env>(
    env: &E,
    dir: &Path,
    name: &str,
    line: &str,
    scope: BTreeSet<String>,
    max_op: Option<Op>,
    by: &str,
) -> Result<UserKey, UsersError> {
    UserName::new(name)?;
    let key = key_of(line, scope, max_op, by, seconds(env))?;
    match admin::reach(env, dir).await.map_err(failed)? {
        Reached::Server(client) => client
            .add_user_key(name, &key)
            .await
            .map_err(admin::users_refused),
        Reached::Alone(alone) => {
            let added = add_key_in(alone.copies(), name, key).await;
            admin::closed(alone).await.map_err(failed)?;
            added
        }
    }
}

/// `urdd user remove-key`: removes the key of the fingerprint `fingerprint` from the user
/// `name` of the data folder `dir`, as `by`, through the server that holds it, or on the
/// folder's directory if none does.
///
/// # Errors
///
/// As [`remove_key_in`]; and as [`read`].
pub async fn remove_key<E: Env>(
    env: &E,
    dir: &Path,
    name: &str,
    fingerprint: &str,
    by: &str,
) -> Result<UserKey, UsersError> {
    UserName::new(name)?;
    match admin::reach(env, dir).await.map_err(failed)? {
        Reached::Server(client) => client
            .remove_user_key(name, fingerprint, by)
            .await
            .map_err(admin::users_refused),
        Reached::Alone(alone) => {
            let removed = remove_key_in(alone.copies(), name, fingerprint, by).await;
            admin::closed(alone).await.map_err(failed)?;
            removed
        }
    }
}

/// `urdd user grant`: gives the user `name` of the data folder `dir` `access` on `repo`, as
/// `by`, through the server that holds it, or on the folder's directory if none does.
///
/// # Errors
///
/// As [`grant_in`]; and as [`read`].
pub async fn grant<E: Env>(
    env: &E,
    dir: &Path,
    name: &str,
    repo: &str,
    access: Access,
    by: &str,
) -> Result<User, UsersError> {
    UserName::new(name)?;
    check_repo(repo)?;
    match admin::reach(env, dir).await.map_err(failed)? {
        Reached::Server(client) => client
            .grant_user(name, repo, access, by)
            .await
            .map_err(admin::users_refused),
        Reached::Alone(alone) => {
            let granted = grant_in(alone.copies(), name, repo, access, by).await;
            admin::closed(alone).await.map_err(failed)?;
            granted
        }
    }
}
