//! The users and the revoked tokens, through the admin service: what `urdd user` and
//! `urdd token revoke` ask a running server.

use std::collections::BTreeSet;

use connectrpc::{ConnectError, ErrorCode};
use urd_auth::Op;

use super::AdminError;
use crate::copies::{ChangeError, Copies, Step, Tx, stored};
use crate::pb;
use crate::users::{self, User, UserKey, UserName, UsersError};

/// The most ids one revocation takes: one transaction of the directory.
pub(crate) const MAX_REVOKED: usize = 512;

/// The user `user` as the service sends it.
pub(crate) fn user_message(user: &User) -> pb::User {
    pb::User {
        name: user.name.as_str().to_owned(),
        grants: user
            .grants
            .iter()
            .map(|(repo, op)| pb::UserGrant {
                repository: repo.clone(),
                op: op.as_str().to_owned(),
                ..Default::default()
            })
            .collect(),
        users: user.users.iter().cloned().collect(),
        keys: user.keys.iter().map(key_message).collect(),
        ..Default::default()
    }
}

/// The key `key` as the service sends it.
pub(crate) fn key_message(key: &UserKey) -> pb::UserKey {
    pb::UserKey {
        line: key.line.to_string(),
        scope: key.scope.iter().cloned().collect(),
        max_op: key.max_op.map_or("", Op::as_str).to_owned(),
        added_by: key.added_by.clone(),
        added: key.added,
        ..Default::default()
    }
}

/// The user of the message `user`.
///
/// # Errors
///
/// What is wrong with it.
pub(crate) fn user_of(user: &pb::User) -> Result<User, String> {
    let name = UserName::new(&user.name).map_err(|error| error.to_string())?;
    let mut read = User::new(name);
    for grant in &user.grants {
        let op: Op = grant
            .op
            .parse()
            .map_err(|_| format!("{:?} is no operation", grant.op))?;
        read.grants.insert(grant.repository.clone(), op);
    }
    read.users = user.users.iter().cloned().collect();
    read.keys = user.keys.iter().map(key_of).collect::<Result<_, _>>()?;
    Ok(read)
}

/// The key of the message `key`.
///
/// # Errors
///
/// What is wrong with it.
pub(crate) fn key_of(key: &pb::UserKey) -> Result<UserKey, String> {
    let max_op = match key.max_op.as_str() {
        "" => None,
        op => Some(op.parse().map_err(|_| format!("{op:?} is no operation"))?),
    };
    let scope: BTreeSet<String> = key.scope.iter().cloned().collect();
    users::key_of(&key.line, scope, max_op, &key.added_by, key.added)
        .map_err(|error| error.to_string())
}

/// The user of an answer of the service, `user`.
///
/// # Errors
///
/// [`AdminError`] if there is none, or it does not read.
pub(crate) fn user_answered(user: Option<&pb::User>) -> Result<User, AdminError> {
    let user = user.ok_or_else(|| answer_wrong("no user"))?;
    user_of(user).map_err(|why| answer_wrong(&why))
}

/// The key of an answer of the service, `key`.
///
/// # Errors
///
/// [`AdminError`] if there is none, or it does not read.
pub(crate) fn key_answered(key: Option<&pb::UserKey>) -> Result<UserKey, AdminError> {
    let key = key.ok_or_else(|| answer_wrong("no key"))?;
    key_of(key).map_err(|why| answer_wrong(&why))
}

/// The error of an answer that is not as the service sends it, for `why`.
fn answer_wrong(why: &str) -> AdminError {
    AdminError {
        code: ErrorCode::DataLoss,
        message: format!("the server's answer: {why}"),
    }
}

/// The refusal of the service for `error`.
pub(crate) fn refused(error: UsersError) -> ConnectError {
    match error {
        UsersError::NoUser(_) | UsersError::NoKey(_) => ConnectError::not_found(error.to_string()),
        UsersError::Exists(_) => ConnectError::already_exists(error.to_string()),
        UsersError::Invalid(_) => ConnectError::invalid_argument(error.to_string()),
        UsersError::Denied(_) => ConnectError::permission_denied(error.to_string()),
        error => ConnectError::unavailable(error.to_string()),
    }
}

/// The error of a command for the refusal `error` of the service.
pub(crate) fn users_refused(error: AdminError) -> UsersError {
    let why = error.message;
    match error.code {
        ErrorCode::NotFound if why.contains("key") => UsersError::NoKey(why),
        ErrorCode::NotFound => UsersError::NoUser(why),
        ErrorCode::AlreadyExists => UsersError::Exists(why),
        ErrorCode::InvalidArgument => UsersError::Invalid(why),
        ErrorCode::PermissionDenied => UsersError::Denied(why),
        _ => UsersError::Failed(why),
    }
}

/// The ids of revoked tokens `ids`, in hexadecimal, as bytes.
///
/// # Errors
///
/// `invalid_argument` for one that is not an id, or more than [`MAX_REVOKED`].
pub(crate) fn revoked_ids(ids: &[String]) -> Result<Vec<Vec<u8>>, ConnectError> {
    if ids.len() > MAX_REVOKED {
        return Err(ConnectError::invalid_argument(format!(
            "at most {MAX_REVOKED} ids at once"
        )));
    }
    ids.iter()
        .map(|id| {
            urd_auth::Revoked::parse(id)
                .ok()
                .and_then(|revoked| revoked.ids().next().map(<[u8]>::to_vec))
                .ok_or_else(|| ConnectError::invalid_argument(format!("{id:?} is no token's id")))
        })
        .collect()
}

/// Revokes the tokens of the ids `ids`, which expire at `expires` (0 if unknown), through
/// `copies`, in one transaction: answered once every node serving calls refuses them. Gives
/// how many were not revoked before.
///
/// # Errors
///
/// [`ChangeError::Failed`] if the directory fails.
pub(crate) async fn revoke(
    copies: &Copies,
    ids: &[Vec<u8>],
    expires: u64,
) -> Result<u32, ChangeError<std::convert::Infallible>> {
    copies
        .change(|view| {
            let mut tx = Tx::new();
            let mut new = 0;
            for id in ids {
                let key = stored::revoked_key(id);
                if view.entry(&key).is_none() {
                    tx.put(view, key, stored::encode_revoked(expires));
                    new += 1;
                }
            }
            if tx.is_empty() {
                return Step::Done(0);
            }
            tx.removes();
            Step::Write(tx, new)
        })
        .await
}
