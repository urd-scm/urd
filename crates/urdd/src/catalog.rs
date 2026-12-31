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
use crate::making::{MakeError, Making};
use crate::names::RepoName;
use crate::registry::Entry;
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
}

impl<E: Env, A: RepoApi + 'static> Service<E, A> {
    /// The service of `repos`, whose tokens `verifier` checks.
    pub(crate) fn new(env: E, repos: Arc<Repos<E, A>>, verifier: Arc<Verifier>) -> Self {
        Self {
            env,
            repos,
            verifier,
        }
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

    /// Whether `token` reads the repository `entry`: a public one, or one its token reads.
    fn reads(&self, token: &str, entry: &Entry) -> bool {
        entry.record.public
            || self
                .check(token, entry.record.name.as_str(), Op::Read)
                .is_ok()
    }

    /// The check of `token` for `op` on the repository `name`.
    fn check(&self, token: &str, name: &str, op: Op) -> Result<Caller, Refusal> {
        let call = Call {
            target: Target::Repo(name),
            op,
        };
        self.verifier.check(token, &call, self.env.now())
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
            let token = Self::token(&context)?;
            let (caller, admin) = self.maker(token)?;
            let making = making(&request, &caller.user, admin)?;
            let id = self
                .repos
                .create(&making)
                .await
                .map_err(|error| refused(&request.name, &caller.user, error))?;
            Response::ok(pb::CreateResponse {
                id: id.to_string(),
                ..Default::default()
            })
        }
    }

    fn list(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::ListRequest>,
    ) -> impl Future<Output = ServiceResult<pb::ListResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let token = Self::token(&context)?;
            let caller = self
                .verifier
                .caller(token, self.env.now())
                .map_err(|refusal| ConnectError::unauthenticated(refusal.to_string()))?;
            let limit = match request.limit {
                0 => MAX_PAGE,
                limit => limit.min(MAX_PAGE),
            };
            let made =
                |entry: &Entry| !caller.user.is_empty() && entry.record.made_by == caller.user;
            let (page, more) =
                self.repos
                    .registry()
                    .list(request.after.as_deref(), limit as usize, |entry| {
                        (!request.made || made(entry)) && self.reads(token, entry)
                    });
            let repositories = page
                .iter()
                .map(|entry| pb::Repository {
                    name: entry.record.name.as_str().to_owned(),
                    id: entry.record.id.to_string(),
                    public: entry.record.public,
                    created: i64::try_from(entry.record.made.saturating_mul(1000))
                        .unwrap_or(i64::MAX),
                    made: made(entry),
                    ..Default::default()
                })
                .collect();
            Response::ok(pb::ListResponse {
                repositories,
                more,
                ..Default::default()
            })
        }
    }

    fn set_public(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::SetPublicRequest>,
    ) -> impl Future<Output = ServiceResult<pb::SetPublicResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let token = Self::token(&context)?;
            let name = request.name.as_str();
            let now = self.env.now();
            let allowed = self
                .check(token, name, Op::Admin)
                .or_else(|_| self.verifier.check_users(token, Target::Repo(name), now));
            let caller = match allowed {
                Err(Refusal::Unauthenticated(why)) => {
                    return Err(ConnectError::unauthenticated(why));
                }
                Ok(caller) if self.repos.registry().found(name).is_some() => caller,
                Ok(_) => return Err(not_found(name)),
                Err(Refusal::Denied(_)) => {
                    return match self.repos.registry().found(name) {
                        Some(entry) if self.reads(token, &entry) => {
                            Err(ConnectError::permission_denied(format!(
                                "the token neither administers {name:?} nor manages its users"
                            )))
                        }
                        _ => Err(not_found(name)),
                    };
                }
            };
            self.repos
                .set_public(name, request.public)
                .await
                .map_err(|error| ConnectError::unavailable(error.to_string()))?;
            tracing::info!(
                by = caller.user,
                repo = name,
                public = request.public,
                "set"
            );
            Response::ok(pb::SetPublicResponse::default())
        }
    }
}
