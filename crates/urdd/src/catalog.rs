//! The service `urd.repos.v1.Repos`, on the address of the repositories: repositories made,
//! listed, and set public or private.
//!
//! - **Making** needs the create right ([`Rights::create`](urd_auth::Rights::create)), which
//!   gives nothing else, or a token that administers every repository. The repository, its
//!   name, its first grants and the record of who made it are one step ([`crate::making`]).
//!   Its first grants give at most `write`, unless the caller administers every repository,
//!   so that a service holding the create right alone never makes an admin. The record
//!   names the token's user, which a right on the repositories its user made reads
//!   (`+created`).
//! - **A name that is taken** answers `already_exists`, with the detail `Taken`: to the
//!   token whose user made that repository, its id, so that a service whose answer was lost
//!   learns it by asking again; to any other, only that the name is taken.
//! - **The list** gives the repositories the caller reads, public ones included; with
//!   `made`, those the token's user made among them.
//! - **Public or private** is set by a token that administers the repository or holds its
//!   users right; a caller that may not read the repository is answered as for one that is
//!   not there.
//! - **Rename, delete, restore and purge** need a token that manages the repository
//!   ([`Verifier::check_manage`]): one that administers it, or holds the manage right of it,
//!   of every repository, or of those its user made, a repository in the trash included
//!   ([`crate::lifecycle`]). A repository in the trash is reached by its restoring and its
//!   purge alone, and by a caller that manages it alone: to every other call and caller it
//!   answers as a name the server does not hold, word for word. A purge names the
//!   repository twice, the second time in `confirm`.
//!
//! Each repository is checked by the name the call gave and by its id
//! ([`Target::Known`]), as the guard of its own calls checks it.
//!
//! Every making and every change is logged: who, what.

use std::future::Future;
use std::sync::Arc;

use connectrpc::{
    ConnectError, ErrorDetail, RequestContext, Response, ServiceRequest, ServiceResult,
};
use urd_auth::{Call, Caller, Op, Refusal, Target, Verifier};
use urd_engine::RepoApi;
use urd_env::Env;
use urd_proto::repos::v1 as pb;

use crate::accounts::bearer;
use crate::lifecycle::LifeError;
use crate::making::{MakeError, Making};
use crate::names::RepoName;
use crate::registry::{Entry, Record};
use crate::repos::Repos;
use crate::users::UserName;

/// The most repositories a page of the list gives.
pub const MAX_PAGE: u32 = 1000;

/// The most first grants of a repository made.
pub const MAX_GRANTS: usize = 64;

/// The service, over the repositories of a server.
pub(crate) struct Service<E: Env, A> {
    env: E,
    repos: Arc<Repos<E, A>>,
    verifier: Arc<Verifier>,
    /// How many days a deleted repository stays in the trash.
    trash_days: u32,
}

impl<E: Env, A: RepoApi + 'static> Service<E, A> {
    /// The service of `repos`, whose tokens `verifier` checks.
    pub(crate) fn new(env: E, repos: Arc<Repos<E, A>>, verifier: Arc<Verifier>) -> Self {
        Self {
            env,
            repos,
            verifier,
            trash_days: crate::config::Trash::default().days,
        }
    }

    /// The same service, whose deleted repositories stay `days` days in the trash.
    pub(crate) fn with_trash_days(mut self, days: u32) -> Self {
        self.trash_days = days;
        self
    }

    /// The token of the call of `context`.
    fn token(context: &RequestContext) -> Result<&str, ConnectError> {
        bearer(context).ok_or_else(|| {
            ConnectError::unauthenticated(
                "the call carries no token: send one in a header `Authorization: Bearer <token>`",
            )
        })
    }

    /// Whether `token` administers every repository.
    fn administers_all(&self, token: &str) -> bool {
        let call = Call {
            target: Target::Server,
            op: Op::Admin,
        };
        self.verifier.check(token, &call, self.env.now()).is_ok()
    }

    /// Whether `token` reads the repository `entry`, live, as a call that names it `name`
    /// does: a public one, or one its token reads.
    fn reads(&self, token: &str, name: &str, entry: &Entry) -> bool {
        entry.is_live() && (entry.record.public || self.check(token, name, entry, Op::Read).is_ok())
    }

    /// The check of `token` for `op` on the repository `entry`, as a call that names it
    /// `name` does.
    fn check(&self, token: &str, name: &str, entry: &Entry, op: Op) -> Result<Caller, Refusal> {
        let id = entry.record.id.to_string();
        let call = Call {
            target: Target::Known { name, id: &id },
            op,
        };
        self.verifier.check(token, &call, self.env.now())
    }

    /// The caller of `token`, which manages the repository `entry` that a call names
    /// `name`; refused as a repository that is not there if it is none, or if the caller
    /// does not manage it and does not read it live.
    fn manager(
        &self,
        token: &str,
        name: &str,
        entry: Option<&Entry>,
    ) -> Result<Caller, ConnectError> {
        let now = self.env.now();
        let Some(entry) = entry else {
            // A token that is not good is refused so, whatever the name.
            self.verifier
                .caller(token, now)
                .map_err(|refusal| ConnectError::unauthenticated(refusal.to_string()))?;
            return Err(not_found(name));
        };
        let id = entry.record.id.to_string();
        match self
            .verifier
            .check_manage(token, Target::Known { name, id: &id }, now)
        {
            Ok(caller) => Ok(caller),
            Err(Refusal::Unauthenticated(why)) => Err(ConnectError::unauthenticated(why)),
            Err(Refusal::Denied(why)) if self.reads(token, name, entry) => {
                Err(ConnectError::permission_denied(why))
            }
            Err(Refusal::Denied(_)) => Err(not_found(name)),
        }
    }

    /// The repository of the name `name` that a restoring or a purge reaches: in the trash
    /// by its name, or live by its name or an old name.
    fn restorable(&self, name: &str) -> Option<Arc<Entry>> {
        let registry = self.repos.registry();
        registry.trashed(name).or_else(|| registry.resolve(name))
    }

    /// The repository of `record` as a list gives it, to the user `user`.
    fn listed(record: &Record, user: &str) -> pb::Repository {
        pb::Repository {
            name: record.name.as_str().to_owned(),
            id: record.id.to_string(),
            public: record.public,
            created: millis(record.made),
            made: !user.is_empty() && record.made_by == user,
            old_names: record
                .old_names
                .iter()
                .map(|name| name.as_str().to_owned())
                .collect(),
            deleted: record.deleted.map_or(0, millis),
            ..Default::default()
        }
    }

    /// Who makes a repository with `token`: a holder of the create right, or a token that
    /// administers every repository; and whether it is the latter.
    fn maker(&self, token: &str) -> Result<(Caller, bool), ConnectError> {
        let admin = self.administers_all(token);
        match self.verifier.check_create(token, self.env.now()) {
            Ok(caller) => Ok((caller, admin)),
            Err(Refusal::Unauthenticated(why)) => Err(ConnectError::unauthenticated(why)),
            Err(Refusal::Denied(_)) if admin => {
                let caller = self
                    .verifier
                    .caller(token, self.env.now())
                    .map_err(|refusal| ConnectError::unauthenticated(refusal.to_string()))?;
                Ok((caller, true))
            }
            Err(Refusal::Denied(_)) => Err(ConnectError::permission_denied(
                "the token does not make repositories: it needs the create right, or to \
                 administer every repository",
            )),
        }
    }
}

/// The repository `request` asks to make, by `by`, which administers every repository if
/// `admin`.
fn making(request: &pb::CreateRequest, by: &str, admin: bool) -> Result<Making, ConnectError> {
    let name = RepoName::new(request.name.as_str())
        .map_err(|why| ConnectError::invalid_argument(why.to_string()))?;
    if request.grants.len() > MAX_GRANTS {
        return Err(ConnectError::invalid_argument(format!(
            "a repository is made with at most {MAX_GRANTS} grants"
        )));
    }
    let mut grants = Vec::new();
    for grant in &request.grants {
        let user = UserName::new(&grant.user)
            .map_err(|error| ConnectError::invalid_argument(error.to_string()))?;
        let op: Op = grant.op.parse().map_err(|_| {
            ConnectError::invalid_argument(format!(
                "{:?} is no operation: read, write or admin",
                grant.op
            ))
        })?;
        if op == Op::Admin && !admin {
            return Err(ConnectError::permission_denied(
                "a first grant of admin is given only by a token that administers every \
                 repository: give read or write",
            ));
        }
        grants.push((user, op));
    }
    Ok(Making {
        name,
        public: request.public,
        grants,
        by: by.to_owned(),
    })
}

/// The answer to a making of `name` by `by`, refused for `error`.
fn refused(name: &str, by: &str, error: MakeError) -> ConnectError {
    match error {
        MakeError::Exists { id, made_by } => {
            let yours = !by.is_empty() && made_by == by;
            let (message, id) = if yours {
                (
                    format!("the repository {name:?} is there already, made by you: {id}"),
                    id.to_string(),
                )
            } else {
                (format!("the name {name:?} is taken"), String::new())
            };
            let taken = pb::Taken {
                yours,
                id,
                ..Default::default()
            };
            ConnectError::already_exists(message)
                .with_detail(ErrorDetail::from_message(urd_proto::TAKEN_DETAIL, &taken))
        }
        MakeError::NoUser(user) => {
            ConnectError::not_found(format!("there is no user {user:?} to grant"))
        }
        MakeError::Invalid(why) => ConnectError::invalid_argument(why),
        error => {
            tracing::error!(repo = name, %error, "can't make the repository");
            ConnectError::unavailable(format!("the server can't make the repository: {error}"))
        }
    }
}

/// The answer to a call on the repository `name` that the caller may not read, or that is
/// not there: the same words for both, as the repositories' own calls give.
pub(crate) fn not_found(name: &str) -> ConnectError {
    ConnectError::not_found(format!("no repository named {name:?}"))
}

/// `seconds` since 1970, in milliseconds.
fn millis(seconds: u64) -> i64 {
    i64::try_from(seconds.saturating_mul(1000)).unwrap_or(i64::MAX)
}

/// The answer to a change of the repository a call named `name`, refused for `error`.
pub(crate) fn life_refused(name: &str, error: LifeError) -> ConnectError {
    match error {
        LifeError::NotFound => not_found(name),
        LifeError::Taken(_) => ConnectError::already_exists(format!(
            "a repository holds the name {name:?}: its name, or the name of one in the trash"
        )),
        error => {
            tracing::error!(repo = name, %error, "can't change the repository");
            ConnectError::unavailable(format!("the server can't change the repository: {error}"))
        }
    }
}

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl<E: Env, A: RepoApi + 'static> pb::Repos for Service<E, A> {
    fn create(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::CreateRequest>,
    ) -> impl Future<Output = ServiceResult<pb::CreateResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let (request, context) = (&request, &context);
            self.repos
                .copies()
                .refusing(|| async move {
                    let token = Self::token(context)?;
                    let (caller, admin) = self.maker(token)?;
                    let making = making(request, &caller.user, admin)?;
                    let id = self
                        .repos
                        .create(&making)
                        .await
                        .map_err(|error| refused(&request.name, &caller.user, error))?;
                    Response::ok(pb::CreateResponse {
                        id: id.to_string(),
                        ..Default::default()
                    })
                })
                .await
        }
    }

    fn list(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::ListRequest>,
    ) -> impl Future<Output = ServiceResult<pb::ListResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let (request, context) = (&request, &context);
            self.repos
                .copies()
                .refusing(|| async move {
                    let token = Self::token(context)?;
                    let caller = self
                        .verifier
                        .caller(token, self.env.now())
                        .map_err(|refusal| ConnectError::unauthenticated(refusal.to_string()))?;
                    let limit = match request.limit {
                        0 => MAX_PAGE,
                        limit => limit.min(MAX_PAGE),
                    };
                    let made = |entry: &Entry| {
                        !caller.user.is_empty() && entry.record.made_by == caller.user
                    };
                    let now = self.env.now();
                    // The trash, to those who manage each repository of it; the live ones, to those
                    // who read them.
                    let keep = |entry: &Entry| {
                        let name = entry.record.name.as_str();
                        let kept = !request.made || made(entry);
                        kept && if request.trashed {
                            let id = entry.record.id.to_string();
                            let target = Target::Known { name, id: &id };
                            self.verifier.check_manage(token, target, now).is_ok()
                        } else {
                            self.reads(token, name, entry)
                        }
                    };
                    let (page, more) = self.repos.registry().list(
                        (request.after.as_deref(), limit as usize),
                        request.trashed,
                        keep,
                    );
                    let repositories = page
                        .iter()
                        .map(|entry| Self::listed(&entry.record, &caller.user))
                        .collect();
                    Response::ok(pb::ListResponse {
                        repositories,
                        more,
                        ..Default::default()
                    })
                })
                .await
        }
    }

    fn set_public(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::SetPublicRequest>,
    ) -> impl Future<Output = ServiceResult<pb::SetPublicResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let (request, context) = (&request, &context);
            self.repos
                .copies()
                .refusing(|| async move {
                    let token = Self::token(context)?;
                    let name = request.name.as_str();
                    let now = self.env.now();
                    let Some(entry) = self.repos.registry().resolve(name) else {
                        self.verifier.caller(token, now).map_err(|refusal| {
                            ConnectError::unauthenticated(refusal.to_string())
                        })?;
                        return Err(not_found(name));
                    };
                    let id = entry.record.id.to_string();
                    let allowed = self.check(token, name, &entry, Op::Admin).or_else(|_| {
                        let target = Target::Known { name, id: &id };
                        self.verifier.check_users(token, target, now)
                    });
                    let caller = match allowed {
                        Err(Refusal::Unauthenticated(why)) => {
                            return Err(ConnectError::unauthenticated(why));
                        }
                        Ok(caller) => caller,
                        Err(Refusal::Denied(_)) if self.reads(token, name, &entry) => {
                            return Err(ConnectError::permission_denied(format!(
                                "the token neither administers {name:?} nor manages its users"
                            )));
                        }
                        Err(Refusal::Denied(_)) => return Err(not_found(name)),
                    };
                    self.repos
                        .set_public(entry.record.id, request.public)
                        .await
                        .map_err(|error| ConnectError::unavailable(error.to_string()))?;
                    tracing::info!(
                        by = caller.user,
                        repo = name,
                        public = request.public,
                        "set"
                    );
                    Response::ok(pb::SetPublicResponse::default())
                })
                .await
        }
    }

    fn rename(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::RenameRequest>,
    ) -> impl Future<Output = ServiceResult<pb::RenameResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let (request, context) = (&request, &context);
            self.repos
                .copies()
                .refusing(|| async move {
                    let token = Self::token(context)?;
                    let name = request.name.as_str();
                    let entry = self.repos.registry().resolve(name);
                    let caller = self.manager(token, name, entry.as_deref())?;
                    let to = RepoName::new(request.new_name.as_str())
                        .map_err(|why| ConnectError::invalid_argument(why.to_string()))?;
                    let id = entry
                        .map(|entry| entry.record.id)
                        .ok_or_else(|| not_found(name))?;
                    let record = self
                        .repos
                        .rename(id, &to)
                        .await
                        .map_err(|error| match error {
                            LifeError::Taken(_) => life_refused(to.as_str(), error),
                            error => life_refused(name, error),
                        })?;
                    tracing::info!(
                        by = caller.user,
                        repo = record.name.as_str(),
                        from = name,
                        "renamed"
                    );
                    Response::ok(pb::RenameResponse::default())
                })
                .await
        }
    }

    fn delete(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::DeleteRequest>,
    ) -> impl Future<Output = ServiceResult<pb::DeleteResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let (request, context) = (&request, &context);
            self.repos
                .copies()
                .refusing(|| async move {
                    let token = Self::token(context)?;
                    let name = request.name.as_str();
                    let entry = self.repos.registry().resolve(name);
                    let caller = self.manager(token, name, entry.as_deref())?;
                    let id = entry
                        .map(|entry| entry.record.id)
                        .ok_or_else(|| not_found(name))?;
                    let record = self
                        .repos
                        .delete(id)
                        .await
                        .map_err(|error| life_refused(name, error))?;
                    tracing::info!(by = caller.user, repo = record.name.as_str(), "deleted");
                    let kept = u64::from(self.trash_days).saturating_mul(24 * 60 * 60);
                    let purged = record.deleted.unwrap_or_default().saturating_add(kept);
                    Response::ok(pb::DeleteResponse {
                        purged: millis(purged),
                        ..Default::default()
                    })
                })
                .await
        }
    }

    fn restore(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::RestoreRequest>,
    ) -> impl Future<Output = ServiceResult<pb::RestoreResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let (request, context) = (&request, &context);
            self.repos
                .copies()
                .refusing(|| async move {
                    let token = Self::token(context)?;
                    let name = request.name.as_str();
                    let entry = self.restorable(name);
                    let caller = self.manager(token, name, entry.as_deref())?;
                    let id = entry
                        .map(|entry| entry.record.id)
                        .ok_or_else(|| not_found(name))?;
                    let record = self
                        .repos
                        .restore(id)
                        .await
                        .map_err(|error| life_refused(name, error))?;
                    tracing::info!(by = caller.user, repo = record.name.as_str(), "restored");
                    Response::ok(pb::RestoreResponse::default())
                })
                .await
        }
    }

    fn purge(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::PurgeRequest>,
    ) -> impl Future<Output = ServiceResult<pb::PurgeResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let (request, context) = (&request, &context);
            self.repos.copies().refusing(|| async move {
            let token = Self::token(context)?;
            let name = request.name.as_str();
            let entry = self.restorable(name);
            let caller = self.manager(token, name, entry.as_deref())?;
            let entry = entry.ok_or_else(|| not_found(name))?;
            let now = entry.record.name.as_str();
            if request.confirm != now {
                return Err(ConnectError::invalid_argument(format!(
                    "a purge is confirmed with the repository's name, {now:?}: nothing was purged"
                )));
            }
            let record = self
                .repos
                .purge(entry.record.id)
                .await
                .map_err(|error| life_refused(name, error))?;
            tracing::info!(by = caller.user, repo = record.name.as_str(), "purging");
            Response::ok(pb::PurgeResponse::default())
            }).await
        }
    }
}
