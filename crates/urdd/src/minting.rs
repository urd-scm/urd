//! Tokens minted for a user at the call of a service that acts for people, such as a forge:
//! the service `urd.auth.v1.Tokens`, on the address of the repositories.
//!
//! The service holds a token of the **mint right** of some repositories, which the server's
//! admin makes on the folder (`urdd token mint --user forge --op mint --repo mono`), and
//! asks for a token of a user when that user acts through it. What the service then does
//! with the token is stamped and checked as that user: an approval names them, a land
//! checks their rights. No operation holds the mint right, `admin` neither.
//!
//! **What a minted token allows**, at each call, is on each repository asked that the
//! caller's mint right covered, the user's own grant there as it is then
//! ([`User::rights_capped`], as a sign-in reads it), lowered to the operation asked, `read`
//! or `write` ([`crate::roster`]). Never `admin`, never the users right, never the mint
//! right: a service never gets through a person more than the person may do, nor more than
//! reading and writing. The token holds the repositories and the operation, never the
//! grants: a grant taken away refuses its next call. A mint is refused if the user holds no
//! grant on any of them when it is asked ([`rights`]), and its answer says what the token
//! allows then.
//!
//! **A minted token lasts [`MAX_TTL`] at most**, 15 minutes, the default. It names its user,
//! and the token that asked for it, by the id of its first block ([`MintedBy`]), with the
//! agent the service says acts for the user, if it says one.
//!
//! **Revoking the token of the mint right revokes the tokens it had minted**, at once: they
//! carry its id, and a server refuses a token whose maker's id is on its list of revoked
//! tokens, from the next call after it reads the list again (on SIGHUP), as it refuses the
//! maker itself.
//!
//! **Every mint is logged** at `info`, with the id of the token that asked, its user, the
//! user, the repositories and what each allows, the operation asked, the expiry and the id
//! of the new token; every refusal at `warn`, with why. Never a token itself.
//!
//! A refusal is `unauthenticated` for no token or one that is not good; `invalid_argument`
//! for a request that does not read; `permission_denied`, saying why, if the caller's mint
//! right covers none of the repositories asked, if there is no such user, or if the user
//! has no grant on any repository asked that the caller covers: in that order, so that a
//! caller learns nothing of the users of the repositories it does not cover.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use urd_auth::{Agent, MintedBy, Op, Person, Refusal, Repos, RootKey, Target, Verifier, Via};
use urd_env::Env;
use urd_proto::auth::v1 as pb;
use urd_types::agent::{AgentId, AgentProgram, Model};

use crate::accounts::bearer;
use crate::copies::Copies;
use crate::login::millis;
use crate::names::RepoName;
use crate::registry::Registry;
use crate::users::{User, UserName};

/// The longest a minted token lasts, and how long it lasts unless asked for less.
pub const MAX_TTL: Duration = Duration::from_mins(15);

/// The most repositories a mint asks for.
pub const MAX_REPOSITORIES: usize = 64;

/// Why [`rights`] mints no token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// An operation a minted token never holds: `admin`.
    Op(Op),
    /// The caller's mint right covers none of the repositories asked.
    NotCovered,
    /// There is no such user.
    NoUser,
    /// The user has no grant on any repository asked that the caller covers.
    NoGrant,
}

/// The rights of a token minted for `user` (`None` if there is no such user), asked for
/// the repositories `asked` and the operation `op`, by a caller whose mint right covers
/// the repositories `covered`: on each repository of both, the user's grant there, lowered
/// to `op`, in the order of the names; never a users right, never the mint right.
///
/// # Errors
///
/// [`Refused`], checked in its order: `op` is `admin`; no repository asked is covered;
/// there is no such user; the user has no grant on any repository asked and covered.
pub fn rights(
    user: Option<&User>,
    asked: &BTreeSet<RepoName>,
    covered: &BTreeSet<RepoName>,
    op: Op,
) -> Result<Vec<(Repos, Op)>, Refused> {
    if op == Op::Admin {
        return Err(Refused::Op(op));
    }
    let scope: BTreeSet<String> = asked
        .intersection(covered)
        .map(|repo| repo.as_str().to_owned())
        .collect();
    if scope.is_empty() {
        return Err(Refused::NotCovered);
    }
    let user = user.ok_or(Refused::NoUser)?;
    // Capped below `admin`, the users right is left out.
    let (grants, _) = user.rights_capped(&scope, op);
    if grants.is_empty() {
        return Err(Refused::NoGrant);
    }
    Ok(grants)
}

/// The token minted for `user`, asked for the repositories `scope` that the asking token
/// covers and the operation `op`, at the call of `by`, until `expires`: it holds no right,
/// and allows at each call the user's grants on `scope` then, lowered to `op`.
pub fn minted(
    user: &UserName,
    scope: &BTreeSet<RepoName>,
    op: Op,
    by: MintedBy,
    expires: SystemTime,
) -> Person {
    Person {
        user: user.as_str().to_owned(),
        via: Via::Asked {
            repos: scope
                .iter()
                .map(|repo| Repos::One(repo.as_str().to_owned()))
                .collect(),
            op,
        },
        by: Some(by),
        expires,
    }
}

/// `person`, each repository it asked for named by its id, with its name, as `registry`
/// has them: the token reaches the repository by any of its names, its new one after a
/// rename included, and never another repository that takes one of them.
fn by_id(registry: &Registry, person: &mut Person) {
    if let Via::Asked { repos, .. } = &mut person.via {
        for repo in repos.iter_mut() {
            if let Repos::One(name) = repo
                && let Some(id) = registry.id_of(name)
            {
                *repo = Repos::of_id(&id.to_string(), name);
            }
        }
    }
}

/// A request of a mint, read.
#[derive(Clone, Debug)]
struct Asked {
    user: UserName,
    repos: BTreeSet<RepoName>,
    op: Op,
    ttl: Duration,
    agent: Option<Agent>,
}

impl Asked {
    /// The mint `request` asks for.
    ///
    /// # Errors
    ///
    /// `invalid_argument`, saying which field does not read.
    fn read(request: &pb::MintRequest) -> Result<Self, ConnectError> {
        let invalid = |why: String| ConnectError::invalid_argument(why);
        let user = UserName::new(&request.user).map_err(|error| invalid(error.to_string()))?;
        let count = request.repositories.len();
        if count == 0 || count > MAX_REPOSITORIES {
            return Err(invalid(format!(
                "a mint asks for 1 to {MAX_REPOSITORIES} repositories, not {count}"
            )));
        }
        let repos = request
            .repositories
            .iter()
            .map(|name| {
                RepoName::new(name.as_str())
                    .map_err(|error| invalid(format!("repositories: {name:?}: {error}")))
            })
            .collect::<Result<_, _>>()?;
        let op = match request.op.as_str() {
            "read" => Op::Read,
            "write" => Op::Write,
            other => {
                return Err(invalid(format!(
                    "op: {other:?}: a minted token reads or writes, `read` or `write`"
                )));
            }
        };
        let ttl = match Duration::from_secs(u64::from(request.ttl_seconds)) {
            Duration::ZERO => MAX_TTL,
            ttl if ttl > MAX_TTL => {
                return Err(invalid(format!(
                    "ttl_seconds: a minted token lasts {} seconds at most",
                    MAX_TTL.as_secs()
                )));
            }
            ttl => ttl,
        };
        let agent = request
            .agent
            .as_option()
            .map(|agent| agent_of(agent).map_err(|why| invalid(format!("agent: {why}"))))
            .transpose()?;
        Ok(Self {
            user,
            repos,
            op,
            ttl,
            agent,
        })
    }
}

/// The agent of `message`, its form checked as the repositories check it.
fn agent_of(message: &pb::Agent) -> Result<Agent, urd_types::agent::AgentError> {
    let model = Model::new(&message.model)?;
    let id = message.id.as_deref().map(AgentId::new).transpose()?;
    let program = message
        .program
        .as_deref()
        .map(AgentProgram::new)
        .transpose()?;
    Ok(Agent {
        model: model.as_str().to_owned(),
        id: id.map(|id| id.as_str().to_owned()),
        program: program.map(|program| program.as_str().to_owned()),
    })
}

/// A mint that worked: the token, and what to log of it.
struct Made {
    token: urd_auth::Token,
    /// The id of its first block.
    id: String,
    expires: SystemTime,
    user: UserName,
    op: Op,
    grants: Vec<(Repos, Op)>,
    agent: Option<Agent>,
    /// Who asked.
    by: urd_auth::Caller,
}

/// The grants `grants` as text, for a log: `mono:write,docs:read`.
fn shown(grants: &[(Repos, Op)]) -> String {
    let shown: Vec<String> = grants
        .iter()
        .map(|(repo, op)| format!("{repo}:{op}"))
        .collect();
    shown.join(",")
}

/// The mints of a server.
pub(crate) struct Minter<E: Env> {
    env: E,
    /// The copies of the users and of the repositories, read again from the directory
    /// before a mint is refused.
    copies: Arc<Copies>,
    key: Arc<RootKey>,
    verifier: Arc<Verifier>,
}

impl<E: Env> Minter<E> {
    /// The mints for the users of `copies`, whose tokens `key` signs and `verifier`
    /// checks.
    pub(crate) fn new(
        env: E,
        copies: Arc<Copies>,
        key: Arc<RootKey>,
        verifier: Arc<Verifier>,
    ) -> Self {
        Self {
            env,
            copies,
            key,
            verifier,
        }
    }

    /// The mint of `request`, asked with the token `token`; logged, a refusal with why.
    async fn mint(
        &self,
        token: Option<&str>,
        request: &pb::MintRequest,
    ) -> Result<Made, ConnectError> {
        let mut by = None;
        let made = self.made(token, request, &mut by).await;
        match &made {
            Ok(made) => tracing::info!(
                target: "urdd::mint",
                by = %made.by.token,
                by_user = %made.by.user,
                user = %made.user,
                grants = %shown(&made.grants),
                op = %made.op,
                expires = millis(made.expires) / 1000,
                agent = %made.agent.as_ref().map_or("", |agent| agent.model.as_str()),
                id = %made.id,
                "minted a token"
            ),
            // What the request says is the caller's, and quoted.
            Err(answer) => tracing::warn!(
                target: "urdd::mint",
                by = %by.as_ref().map_or("", |by| by.token.as_str()),
                by_user = %by.as_ref().map_or("", |by| by.user.as_str()),
                user = ?request.user,
                repositories = ?request.repositories,
                op = ?request.op,
                why = %answer.message.as_deref().unwrap_or_default(),
                "refused a mint"
            ),
        }
        made
    }

    /// As [`Minter::mint`], unlogged; `by` set to who asks once its token is found good.
    async fn made(
        &self,
        token: Option<&str>,
        request: &pb::MintRequest,
        by: &mut Option<urd_auth::Caller>,
    ) -> Result<Made, ConnectError> {
        let token = token.ok_or_else(|| {
            ConnectError::unauthenticated(
                "the call carries no token: send one in a header `Authorization: Bearer <token>`",
            )
        })?;
        let now = self.env.now();
        let caller = self
            .verifier
            .caller(token, now)
            .map_err(|refusal| ConnectError::unauthenticated(refusal.to_string()))?;
        let caller = by.insert(caller).clone();
        let asked = Asked::read(request)?;
        // From the copies; a refusal only once they were read again from the directory.
        let mut synced = false;
        let (covered, grants) = loop {
            let covered = self.covered(token, &asked.repos, now)?;
            let user = self.copies.user(&asked.user).await.map_err(|error| {
                tracing::error!(target: "urdd::mint", %error, "can't read the user");
                ConnectError::unavailable("the server can't read its users")
            })?;
            match rights(user.as_ref(), &asked.repos, &covered, asked.op) {
                Ok(grants) => break (covered, grants),
                Err(refused) if synced => return Err(denied(&refused, &asked)),
                Err(_) => {
                    self.copies.sync().await.map_err(|error| {
                        ConnectError::unavailable(format!("the server's registry: {error}"))
                    })?;
                    synced = true;
                }
            }
        };
        // To the second, as the token holds it.
        let seconds = now
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let expires = UNIX_EPOCH + Duration::from_secs(seconds) + asked.ttl;
        let maker = MintedBy {
            token: caller.token.clone(),
            agent: asked.agent.clone(),
        };
        let scope = asked.repos.intersection(&covered).cloned().collect();
        let mut person = minted(&asked.user, &scope, asked.op, maker, expires);
        by_id(self.copies.registry(), &mut person);
        let token = self.key.mint_person(&self.env, &person).map_err(|error| {
            tracing::error!(target: "urdd::mint", %error, "can't mint a token");
            ConnectError::unavailable(format!("can't mint a token: {error}"))
        })?;
        let id = token.ids().ok().and_then(|ids| ids.into_iter().next());
        Ok(Made {
            id: id.unwrap_or_default(),
            token,
            expires,
            user: asked.user,
            op: asked.op,
            grants,
            agent: asked.agent,
            by: caller,
        })
    }

    /// The repositories of `asked` whose tokens `token` has the server mint, at `now`.
    ///
    /// # Errors
    ///
    /// `unauthenticated` if the token is no longer good.
    fn covered(
        &self,
        token: &str,
        asked: &BTreeSet<RepoName>,
        now: SystemTime,
    ) -> Result<BTreeSet<RepoName>, ConnectError> {
        let mut covered = BTreeSet::new();
        for repo in asked {
            let id = self
                .copies
                .registry()
                .id_of(repo.as_str())
                .map(|id| id.to_string());
            let target = match &id {
                Some(id) => Target::Known {
                    name: repo.as_str(),
                    id,
                },
                None => Target::Repo(repo.as_str()),
            };
            match self.verifier.check_mint(token, target, now) {
                Ok(_) => {
                    covered.insert(repo.clone());
                }
                Err(Refusal::Denied(_)) => {}
                Err(Refusal::Unauthenticated(why)) => {
                    return Err(ConnectError::unauthenticated(why));
                }
            }
        }
        Ok(covered)
    }
}

/// The refusal of `refused`, for a mint asked as `asked`.
fn denied(refused: &Refused, asked: &Asked) -> ConnectError {
    let names = || {
        let names: Vec<&str> = asked.repos.iter().map(RepoName::as_str).collect();
        names.join(", ")
    };
    match refused {
        Refused::Op(op) => {
            ConnectError::invalid_argument(format!("op: a minted token never allows {op}"))
        }
        Refused::NotCovered => ConnectError::permission_denied(format!(
            "the token does not mint tokens for any of {}",
            names()
        )),
        Refused::NoUser => {
            ConnectError::permission_denied(format!("there is no user {}", asked.user))
        }
        Refused::NoGrant => ConnectError::permission_denied(format!(
            "the user {} has no grant on any of {} that the token mints for",
            asked.user,
            names()
        )),
    }
}

/// The service, over the mints of a server.
pub(crate) struct Service<E: Env>(pub(crate) Arc<Minter<E>>);

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl<E: Env> pb::Tokens for Service<E> {
    fn mint(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::MintRequest>,
    ) -> impl Future<Output = ServiceResult<pb::MintResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let made = self.0.mint(bearer(&context), &request).await?;
            Response::ok(pb::MintResponse {
                token: made.token.as_str().to_owned(),
                expires: millis(made.expires),
                grants: made
                    .grants
                    .iter()
                    .map(|(repo, op)| pb::Grant {
                        repo: repo.as_str().to_owned(),
                        op: op.as_str().to_owned(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            })
        }
    }
}

#[cfg(test)]
mod tests;
