//! The service `urd.users.v1.Users`, on the address of the repositories: the users of the
//! server, shown and changed by three kinds of callers.
//!
//! - **An admin**, whose token administers every repository, does everything.
//! - **A holder of the users right** of some repositories ([`Rights::users`]) makes users,
//!   adds and removes their keys, and grants them `read` or `write` on those repositories.
//!   It manages only the users who hold no more than that there: none whose grants, within
//!   its repositories, administer one or hold the users right, so that the right never
//!   gives more than writing. It sees of a user only the grants and the users right of its
//!   repositories, and the keys whose scope is within them; the keys it adds have its
//!   repositories as their scope and `write` as their cap, so that they never sign in above
//!   writing, even once their user is made an admin; and it removes only keys within its
//!   repositories. A users right on the repositories its user made (`+created`) reaches
//!   those its user made at the call, and those it makes later: the keys it adds have the
//!   scope `+created:<user>`, which the server reads at each call, not the list of the
//!   moment.
//! - **Any other user**, by the token of a sign-in, shows its own user and adds a key to it
//!   with the proof that it holds one of its keys already: a challenge of
//!   `urd.auth.v1.Auth` for that key, signed. The new key has the scope and the cap of the
//!   key of the proof. A user removes one of its own keys with the proof of another, never
//!   of the key removed, and of one that reaches at least as far in its scope and its cap:
//!   a lost key goes without an admin, and a narrower key, such as one a holder of the
//!   users right added, removes none that reaches further. A holder of the users right
//!   removes its own keys so too. A token narrowed to operations or to a repository reaches
//!   none of this.
//!
//! Every change is logged: who, what, of which user. Each call is answered from the copy
//! of the registry read from the directory linearizably once it came (see
//! [`crate::copies`]), so that a refusal never comes from a copy behind: these calls are
//! few, and one that spends a proof can't be run again on a copy read afterwards.
//!
//! [`Rights::users`]: urd_auth::Rights::users

use std::collections::BTreeSet;
use std::sync::Arc;

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use http::header::AUTHORIZATION;
use urd_auth::ssh::KeyLine;
use urd_auth::{Call, Op, Refusal, Repos, Target, Verifier};
use urd_env::Env;
use urd_proto::users::v1 as pb;

use crate::copies::Copies;
use crate::login::{Login, Proven};
use crate::users::{self, Access, User, UserKey, UserName, UsersError};

/// Who calls, as the token of the call says.
#[derive(Clone, Debug)]
enum Caller {
    /// An admin of every repository.
    Admin(String),
    /// A holder of the users right of these repositories.
    Users(String, Managed),
    /// A user who signed in, with neither.
    Own(String),
}

/// The repositories of a users right, at a call.
#[derive(Clone, Debug)]
struct Managed {
    /// The repositories by their names, or every one.
    scope: Vec<Repos>,
    /// The names of the repositories the right's user made, at the call, if the right holds
    /// them (`+created`).
    made: Option<BTreeSet<String>>,
}

impl Caller {
    /// The user of the token.
    fn user(&self) -> &str {
        match self {
            Self::Admin(user) | Self::Users(user, _) | Self::Own(user) => user,
        }
    }

    /// Whether the caller sees and changes what a grant of `repo` gives: every repository
    /// for an admin, those of the users right for its holder, none for a user alone.
    fn reaches(&self, repo: &str) -> bool {
        match self {
            Self::Admin(_) => true,
            Self::Users(_, managed) => {
                managed.scope.iter().any(|reached| match reached {
                    Repos::All => true,
                    Repos::One(name) => name == repo,
                    // Each by its name, once the caller was read.
                    Repos::Id { .. } | Repos::Created => false,
                }) || managed
                    .made
                    .as_ref()
                    .is_some_and(|made| made.contains(repo))
            }
            Self::Own(_) => false,
        }
    }

    /// Whether the caller sees and removes a key of the scope `scope`: one whose every
    /// repository it reaches, and whose `+created:<user>` is of its own user's, if its right
    /// holds what that user made.
    fn reaches_scope(&self, scope: &BTreeSet<String>) -> bool {
        scope
            .iter()
            .all(|entry| match entry.strip_prefix(users::CREATED_SCOPE) {
                Some(maker) => match self {
                    Self::Admin(_) => true,
                    Self::Users(user, managed) => managed.made.is_some() && maker == user,
                    Self::Own(_) => false,
                },
                None => self.reaches(entry),
            })
    }

    /// The scope and the cap of the keys a manager adds: those of every repository and no
    /// cap for an admin; the repositories of its right and `write` for a holder of the
    /// users right, which gives no more.
    fn reach(&self) -> (BTreeSet<String>, Option<Op>) {
        match self {
            Self::Users(user, managed) => (
                managed
                    .scope
                    .iter()
                    .map(|repo| match repo {
                        Repos::Created => format!("{}{user}", users::CREATED_SCOPE),
                        repo => repo.as_str().to_owned(),
                    })
                    .collect(),
                Some(Op::Write),
            ),
            Self::Admin(_) | Self::Own(_) => (BTreeSet::from(["*".to_owned()]), None),
        }
    }
}

/// Whether a holder of the users right of `caller`'s repositories manages `user`: one whose
/// grants, within them, administer none and hold no users right.
fn manages(caller: &Caller, user: &User) -> bool {
    let Caller::Users(_, managed) = caller else {
        return matches!(caller, Caller::Admin(_));
    };
    let names: BTreeSet<String> = managed
        .scope
        .iter()
        .filter(|repo| **repo != Repos::Created)
        .map(|repo| repo.as_str().to_owned())
        .chain(managed.made.iter().flatten().cloned())
        .collect();
    let (grants, managed) = user.rights(&names);
    managed.is_empty() && grants.iter().all(|(_, op)| *op != Op::Admin)
}

/// The refusal of a holder of the users right that does not manage `user`.
fn not_managed(user: &User) -> UsersError {
    UsersError::Denied(format!(
        "the user {} administers or manages the users of one of your repositories: only an \
         admin changes it",
        user.name
    ))
}

/// Whether `caller`, a manager, removes the key of `fingerprint` from `user`: it manages the
/// user, and reaches the key's scope.
fn check_managed_removal(
    caller: &Caller,
    user: &User,
    fingerprint: &str,
) -> Result<(), UsersError> {
    if !manages(caller, user) {
        return Err(not_managed(user));
    }
    let reached = user
        .keys
        .iter()
        .any(|key| key.line.key.fingerprint() == fingerprint && caller.reaches_scope(&key.scope));
    if !reached {
        return Err(UsersError::NoKey(fingerprint.to_owned()));
    }
    Ok(())
}

/// Whether the holder of `proving`, a key of `user` when it was proven, removes the key of
/// `fingerprint` from `user`: the user holds both still, they are two, and `proving`
/// reaches at least as far.
fn check_own_removal(user: &User, proving: &UserKey, fingerprint: &str) -> Result<(), UsersError> {
    let removed = user
        .keys
        .iter()
        .find(|key| key.line.key.fingerprint() == fingerprint)
        .ok_or_else(|| UsersError::NoKey(fingerprint.to_owned()))?;
    if removed.line.key == proving.line.key {
        return Err(UsersError::Denied(
            "the key of the proof is the key removed: prove with another of your keys".to_owned(),
        ));
    }
    let proving = user.key(&proving.line.key).ok_or_else(|| {
        UsersError::Denied("the key of the proof is no longer one of yours".to_owned())
    })?;
    if !proving.reaches_as_far_as(removed) {
        return Err(UsersError::Denied(
            "the key of the proof reaches less far than the key removed, in its repositories \
             or its cap: prove with a key that reaches as far, or ask an admin"
                .to_owned(),
        ));
    }
    Ok(())
}

/// The answer of a call that failed on `error`.
fn failed(error: UsersError) -> ConnectError {
    match error {
        UsersError::NoUser(_) | UsersError::NoKey(_) => ConnectError::not_found(error.to_string()),
        UsersError::Exists(_) => ConnectError::already_exists(error.to_string()),
        UsersError::Invalid(_) => ConnectError::invalid_argument(error.to_string()),
        UsersError::Denied(_) => ConnectError::permission_denied(error.to_string()),
        error => {
            tracing::error!(target: "urdd::users", %error, "can't reach the users");
            ConnectError::unavailable(format!("the server can't reach its users: {error}"))
        }
    }
}

/// The user as `caller` sees it.
fn shown(caller: &Caller, user: &User) -> pb::User {
    let grants = user
        .grants
        .iter()
        .filter(|(repo, _)| matches!(caller, Caller::Own(_)) || caller.reaches(repo))
        .map(|(repo, op)| pb::Grant {
            repo: repo.clone(),
            op: op.as_str().to_owned(),
            ..Default::default()
        })
        .collect();
    let users = user
        .users
        .iter()
        .filter(|repo| matches!(caller, Caller::Own(_)) || caller.reaches(repo))
        .cloned()
        .collect();
    let keys = user
        .keys
        .iter()
        .filter(|key| matches!(caller, Caller::Own(_)) || caller.reaches_scope(&key.scope))
        .map(key_message)
        .collect();
    pb::User {
        name: user.name.as_str().to_owned(),
        grants,
        users,
        keys,
        ..Default::default()
    }
}

/// `key` as its message.
fn key_message(key: &UserKey) -> pb::Key {
    pb::Key {
        public_key: key.line.to_string(),
        fingerprint: key.line.key.fingerprint(),
        scope: key.scope.iter().cloned().collect(),
        max_op: key
            .max_op
            .map_or_else(String::new, |cap| cap.as_str().to_owned()),
        added_by: key.added_by.clone(),
        added: i64::try_from(key.added.saturating_mul(1000)).unwrap_or(i64::MAX),
        ..Default::default()
    }
}

/// The token of the header `Authorization: Bearer <token>` of `context`, if it has one.
pub(crate) fn bearer(context: &RequestContext) -> Option<&str> {
    let value = context.headers().get(AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// The service, over the users of a server.
pub(crate) struct Service<E: Env> {
    env: E,
    /// The copies of the users, through which each change of the service is made.
    copies: Arc<Copies>,
    verifier: Arc<Verifier>,
    login: Arc<Login<E>>,
}

impl<E: Env> Service<E> {
    /// The service of the users of `copies`, whose tokens `verifier` checks and whose
    /// proofs `login` checks.
    pub(crate) fn new(
        env: E,
        copies: Arc<Copies>,
        verifier: Arc<Verifier>,
        login: Arc<Login<E>>,
    ) -> Self {
        Self {
            env,
            copies,
            verifier,
            login,
        }
    }

    /// Who calls, by the token of `context`.
    fn caller(&self, context: &RequestContext) -> Result<Caller, ConnectError> {
        let token = bearer(context).ok_or_else(|| {
            ConnectError::unauthenticated(
                "the call carries no token: send one in a header `Authorization: Bearer <token>`",
            )
        })?;
        let now = self.env.now();
        let refused = |refusal| match refusal {
            Refusal::Unauthenticated(why) => ConnectError::unauthenticated(why),
            Refusal::Denied(why) => ConnectError::permission_denied(why),
        };
        let admin = Call {
            target: Target::Server,
            op: Op::Admin,
        };
        if let Ok(caller) = self.verifier.check(token, &admin, now) {
            return Ok(Caller::Admin(caller.user));
        }
        let (caller, scope) = self.verifier.users_of(token, now).map_err(refused)?;
        let registry = self.copies.registry();
        // A repository by its id, by its name now; one that is gone, left out.
        let scope: Vec<Repos> = scope
            .into_iter()
            .filter_map(|repo| match repo {
                Repos::Id { id, .. } => id
                    .strip_prefix(urd_auth::ID_PREFIX)
                    .and_then(|id| id.parse().ok())
                    .and_then(|id| registry.name_of(id))
                    .map(Repos::One),
                repo => Some(repo),
            })
            .collect();
        if !scope.is_empty() {
            // What its user made, read at each call.
            let made = scope.contains(&Repos::Created).then(|| {
                let made = registry.made_by(&caller.user);
                made.into_iter()
                    .filter_map(|id| registry.name_of(id))
                    .collect()
            });
            return Ok(Caller::Users(caller.user, Managed { scope, made }));
        }
        let caller = self.verifier.check_account(token, now).map_err(refused)?;
        Ok(Caller::Own(caller.user))
    }

    /// The user `name` names: the caller's own if it is empty.
    fn named(caller: &Caller, name: &str) -> Result<UserName, ConnectError> {
        let name = if name.is_empty() { caller.user() } else { name };
        UserName::new(name).map_err(failed)
    }

    /// Refuses a caller with neither `admin` nor `users`.
    fn manager(caller: &Caller) -> Result<(), ConnectError> {
        match caller {
            Caller::Own(_) => Err(ConnectError::permission_denied(
                "this needs a token of an admin, or of the users right",
            )),
            Caller::Admin(_) | Caller::Users(..) => Ok(()),
        }
    }

    /// What `proof`, sent by a caller signed in as `user`, proves: that it holds a key of
    /// `user`.
    async fn proven(
        &self,
        context: &RequestContext,
        user: &str,
        proof: &pb::Proof,
    ) -> Result<Proven, ConnectError> {
        let address = self.login.address(context)?;
        self.login
            .prove(user, &proof.challenge, &proof.signature, &address)
            .await
    }

    /// Changes the user `name` with `change`, in one transaction of the directory.
    async fn change<T, C>(&self, name: &UserName, change: C) -> Result<T, ConnectError>
    where
        C: Fn(User) -> Result<(User, T), UsersError>,
    {
        users::change_in(&self.copies, name, |user| {
            change(user.ok_or_else(|| UsersError::NoUser(name.as_str().to_owned()))?)
        })
        .await
        .map_err(failed)
    }
}

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl<E: Env> pb::Users for Service<E> {
    fn show(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::ShowRequest>,
    ) -> impl Future<Output = ServiceResult<pb::ShowResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let (request, context) = (&request, &context);
            self.copies
                .synced(|| async move {
                    let caller = self.caller(context)?;
                    let name = Self::named(&caller, &request.name)?;
                    if matches!(caller, Caller::Own(_)) && name.as_str() != caller.user() {
                        return Err(ConnectError::permission_denied(
                            "a user without the users right shows only its own user",
                        ));
                    }
                    let user = self
                        .copies
                        .user(&name)
                        .await
                        .map_err(|error| failed(UsersError::Failed(error.to_string())))?
                        .ok_or_else(|| failed(UsersError::NoUser(name.as_str().to_owned())))?;
                    Response::ok(pb::ShowResponse {
                        user: shown(&caller, &user).into(),
                        ..Default::default()
                    })
                })
                .await
        }
    }

    async fn list(
        &self,
        context: RequestContext,
        _: ServiceRequest<'_, pb::ListRequest>,
    ) -> ServiceResult<pb::ListResponse> {
        let context = &context;
        self.copies
            .refusing(|| async move { self.list_now(context).await })
            .await
    }

    fn add(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::AddRequest>,
    ) -> impl Future<Output = ServiceResult<pb::AddResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let (request, context) = (&request, &context);
            self.copies
                .synced(|| async move {
                    let caller = self.caller(context)?;
                    Self::manager(&caller)?;
                    let user = users::add_in(&self.copies, &request.name, caller.user())
                        .await
                        .map_err(failed)?;
                    Response::ok(pb::AddResponse {
                        user: shown(&caller, &user).into(),
                        ..Default::default()
                    })
                })
                .await
        }
    }

    fn add_key(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::AddKeyRequest>,
    ) -> impl Future<Output = ServiceResult<pb::AddKeyResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let (request, context) = (&request, &context);
            self.copies
                .synced(|| async move {
                    let caller = self.caller(context)?;
                    let name = Self::named(&caller, &request.name)?;
                    let line: KeyLine =
                        request
                            .public_key
                            .parse()
                            .map_err(|error: urd_auth::ssh::SshError| {
                                ConnectError::invalid_argument(format!("{}: {error}", error.code()))
                            })?;
                    let (scope, max_op) = match &caller {
                        Caller::Own(user) => {
                            if name.as_str() != user {
                                return Err(ConnectError::permission_denied(
                                    "a user without the users right adds keys only to its own user",
                                ));
                            }
                            let proof = request.proof.as_option().ok_or_else(|| {
                        ConnectError::permission_denied(
                            "adding a key to your own user needs the proof that you hold one \
                             of its keys",
                        )
                    })?;
                            let proven = self.proven(context, user, proof).await?;
                            (proven.key.scope, proven.key.max_op)
                        }
                        Caller::Admin(_) | Caller::Users(..) => caller.reach(),
                    };
                    let key = UserKey {
                        line,
                        scope,
                        max_op,
                        added_by: caller.user().to_owned(),
                        added: users::seconds(&self.env),
                    };
                    let fingerprint = key.line.key.fingerprint();
                    let added = self
                        .change(&name, {
                            let caller = caller.clone();
                            move |mut user| {
                                if !manages(&caller, &user) && !matches!(caller, Caller::Own(_)) {
                                    return Err(not_managed(&user));
                                }
                                user.add_key(key.clone())?;
                                Ok((user, key.clone()))
                            }
                        })
                        .await?;
                    tracing::info!(
                        target: "urdd::users",
                        by = caller.user(),
                        user = %name,
                        key = %fingerprint,
                        scope = ?added.scope,
                        max_op = added.max_op.map(Op::as_str),
                        "added a key"
                    );
                    Response::ok(pb::AddKeyResponse {
                        key: key_message(&added).into(),
                        ..Default::default()
                    })
                })
                .await
        }
    }

    fn remove_key(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::RemoveKeyRequest>,
    ) -> impl Future<Output = ServiceResult<pb::RemoveKeyResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let (request, context) = (&request, &context);
            self.copies.synced(|| async move {
            let caller = self.caller(context)?;
            let name = Self::named(&caller, &request.name)?;
            let own = name.as_str() == caller.user();
            let proving = match (&caller, request.proof.as_option()) {
                (Caller::Admin(_), _) => None,
                (_, Some(proof)) if own => {
                    Some(self.proven(context, caller.user(), proof).await?.key)
                }
                (Caller::Own(_), _) if !own => {
                    return Err(ConnectError::permission_denied(
                        "a user without the users right removes only its own keys",
                    ));
                }
                (Caller::Own(_), _) => {
                    return Err(ConnectError::permission_denied(
                        "removing a key of your own user needs the proof that you hold another \
                         of its keys",
                    ));
                }
                (Caller::Users(..), _) => None,
            };
            let proof = proving.as_ref().map(|key| key.line.key.fingerprint());
            let fingerprint = request.fingerprint.clone();
            self.change(&name, {
                let caller = caller.clone();
                move |mut user| {
                    match &proving {
                        Some(proving) => check_own_removal(&user, proving, &fingerprint)?,
                        None => check_managed_removal(&caller, &user, &fingerprint)?,
                    }
                    user.remove_key(&fingerprint)?;
                    Ok((user, ()))
                }
            })
            .await?;
            tracing::info!(
                target: "urdd::users",
                by = caller.user(),
                user = %name,
                key = request.fingerprint,
                proof = proof.as_deref(),
                "removed a key"
            );
            Response::ok(pb::RemoveKeyResponse::default())
            }).await
        }
    }

    fn grant(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::GrantRequest>,
    ) -> impl Future<Output = ServiceResult<pb::GrantResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let (request, context) = (&request, &context);
            self.copies
                .synced(|| async move {
                    let caller = self.caller(context)?;
                    Self::manager(&caller)?;
                    let name = UserName::new(&request.name).map_err(failed)?;
                    let access: Access = request.op.parse().map_err(failed)?;
                    if let Caller::Users(..) = caller {
                        if matches!(access, Access::Op(Op::Admin) | Access::Users) {
                            return Err(ConnectError::permission_denied(
                                "the users right grants read and write alone, and takes them away",
                            ));
                        }
                        if !caller.reaches(&request.repo) {
                            return Err(ConnectError::permission_denied(format!(
                                "your users right does not reach {:?}",
                                request.repo
                            )));
                        }
                    }
                    let user = self
                        .change(&name, {
                            let (caller, repo) = (caller.clone(), request.repo.clone());
                            move |mut user| {
                                if !manages(&caller, &user) {
                                    return Err(not_managed(&user));
                                }
                                user.set(&repo, access)?;
                                Ok((user.clone(), user))
                            }
                        })
                        .await?;
                    tracing::info!(
                        target: "urdd::users",
                        by = caller.user(),
                        user = %name,
                        repo = request.repo,
                        grant = %access,
                        "granted"
                    );
                    Response::ok(pb::GrantResponse {
                        user: shown(&caller, &user).into(),
                        ..Default::default()
                    })
                })
                .await
        }
    }
}

impl<E: Env> Service<E> {
    /// The answer to a call of `list`, of `context`, from the copies.
    async fn list_now(&self, context: &RequestContext) -> ServiceResult<pb::ListResponse> {
        let caller = self.caller(context)?;
        Self::manager(&caller)?;
        self.copies
            .sync()
            .await
            .map_err(|error| failed(UsersError::Failed(error.to_string())))?;
        let names = self.copies.roster().names();
        Response::ok(pb::ListResponse {
            names,
            ..Default::default()
        })
    }
}
