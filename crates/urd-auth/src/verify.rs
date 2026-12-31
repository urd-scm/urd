//! The check of a token against a call: its signatures, its revocation, its expiry, then
//! the policy and its checks.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use biscuit_auth::builder::{Policy, Term, fact, string};
use biscuit_auth::{AuthorizerBuilder, AuthorizerLimits, Biscuit, DeserializationLimits};

use crate::key::PublicKey;
use crate::revoked::Revoked;
use crate::token::{ALL_REPOS, Agent, MintedBy, Op, hex};

/// The most verified tokens a [`Verifier`] keeps: past it, it forgets the oldest.
pub const CACHED: usize = 4096;

/// The most bytes of a token a [`Verifier`] reads: a token of a few narrowings is a few
/// hundred.
const MAX_TOKEN_BYTES: usize = 16 * 1024;

/// The most blocks of a token: its first, and the narrowings of its holders.
const MAX_BLOCKS: usize = 32;

/// The most answers kept of a token within a second: one per repository and operation it
/// is used for.
const ANSWERS: usize = 16;

/// The policy every call must meet, from the facts of a token's first block alone (see the
/// crate's documentation): a grant by hand (`repo` and `op`), or a right of a user's
/// (`right`), that allows the call's operation on its resource; the users right of the
/// resource, for a call that manages users; the mint right of the resource, for a call that
/// mints; or the account of the token's user.
///
/// An operation allows itself and those below it; neither `users`, `mint` nor `account` is
/// below `admin`.
const POLICY: &str = r#"allow if user($user), op($have), operation($need), repo($repo), resource($resource), ($repo == "*" || $repo == $resource), ($have == $need || ($have == "admin" && ($need == "write" || $need == "read")) || ($have == "write" && $need == "read"))
    or user($user), right($repo, $have), operation($need), resource($resource), ($repo == "*" || $repo == $resource), ($have == $need || ($have == "admin" && ($need == "write" || $need == "read")) || ($have == "write" && $need == "read"))
    or user($user), users($repo), operation("users"), resource($resource), ($repo == "*" || $repo == $resource)
    or user($user), mint($repo), operation("mint"), resource($resource), ($repo == "*" || $repo == $resource)
    or user($user), operation("account"), resource("*")"#;

/// What a call needs of a token: the value of its fact `operation`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Need {
    /// An operation on a repository, or on the server.
    Op(Op),
    /// To manage the users of a repository, or of every one: `users`.
    Users,
    /// To reach the account of the token's own user: `account`.
    Account,
    /// To have the server mint tokens for its people: `mint`.
    Mint,
}

impl Need {
    /// Its value in the fact `operation`.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Op(op) => op.as_str(),
            Self::Users => "users",
            Self::Account => "account",
            Self::Mint => "mint",
        }
    }
}

/// What a call is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target<'a> {
    /// A repository, by its name.
    Repo(&'a str),
    /// The server itself, as a service that makes repositories is: only a token for every
    /// repository reaches it.
    Server,
}

/// A call, as a token is checked against it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Call<'a> {
    /// What it is for.
    pub target: Target<'a>,
    /// What it needs.
    pub op: Op,
}

/// Who made a call a token allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    /// The user the token was made for: whom the regions of a repository are checked for.
    pub user: String,
    /// The id of the token's first block, in hexadecimal: what revokes it.
    pub token: String,
    /// The token of the mint right that asked for it, and the agent that token said acts,
    /// if it was minted so.
    pub by: Option<MintedBy>,
}

/// Why a token was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No good token: none, one that does not read, one not signed by this server's key or
    /// changed since, an expired one, a revoked one. The caller needs another.
    Unauthenticated(String),
    /// A good token, which does not allow the call.
    Denied(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthenticated(why) | Self::Denied(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Refusal {}

/// What a check found out of a token once: kept by the token's bytes.
struct Verified {
    token: Biscuit,
    /// The ids of its blocks.
    ids: Vec<Vec<u8>>,
    /// Who a call it allows is made by.
    caller: Caller,
    /// The repositories its first block names in facts `users`: whose users it may manage,
    /// as its checks allow.
    users: Vec<String>,
    /// The id of the token that had it minted, if one did: listed as revoked, it revokes
    /// this one.
    maker: Option<Vec<u8>>,
    /// The expiry of its first block, in seconds since 1970.
    expires: u64,
    /// The answers of its checks in the last second it was checked in.
    answers: Mutex<Answers>,
}

/// The answers of the checks of a token in one second. A check runs on the token's facts,
/// the call's and the time in whole seconds alone, so an answer holds for the same call
/// within its second, and for no other: kept, it spares the next calls the engine.
/// Revocation is not among them: it is looked at on every call.
#[derive(Default)]
struct Answers {
    /// The second, since 1970.
    second: u64,
    /// The resource and what each call needs, and its answer.
    calls: Vec<(Box<str>, Need, Result<(), Refusal>)>,
}

impl Verified {
    /// The answer kept for a call that needs `need` of `resource`, in the second `now`.
    fn answer(&self, resource: &str, need: Need, now: u64) -> Option<Result<(), Refusal>> {
        let answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        if answers.second != now {
            return None;
        }
        answers
            .calls
            .iter()
            .find(|(kept, kept_need, _)| **kept == *resource && *kept_need == need)
            .map(|(_, _, answer)| answer.clone())
    }

    /// Keeps `answer` for a call that needs `need` of `resource`, in the second `now`: the
    /// answers of another second are forgotten, and past [`ANSWERS`] a new one is not kept.
    fn keep(&self, resource: &str, need: Need, now: u64, answer: &Result<(), Refusal>) {
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        if answers.second != now {
            answers.second = now;
            answers.calls.clear();
        }
        if answers.calls.len() < ANSWERS {
            answers.calls.push((resource.into(), need, answer.clone()));
        }
    }
}

/// The tokens verified, by their text, the oldest first out.
#[derive(Default)]
struct Cache {
    tokens: BTreeMap<Box<str>, Arc<Verified>>,
    order: VecDeque<Box<str>>,
}

/// The checker of a server's tokens: its public key, the tokens it revoked, and the tokens
/// it verified.
pub struct Verifier {
    key: biscuit_auth::PublicKey,
    limits: DeserializationLimits,
    run: AuthorizerLimits,
    /// The policy, read: an error, which refuses every token, if it did not read.
    policy: Result<Policy, String>,
    revoked: RwLock<Arc<Revoked>>,
    cache: Mutex<Cache>,
    /// The most tokens `cache` keeps.
    keep: usize,
}

impl fmt::Debug for Verifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Verifier")
            .field("key", &PublicKey(self.key).to_string())
            .field("revoked", &self.revoked().len())
            .field("cached", &self.cached())
            .finish_non_exhaustive()
    }
}

impl Verifier {
    /// The checker of the tokens `key` signs, none revoked.
    pub fn new(key: PublicKey) -> Self {
        let mut limits = DeserializationLimits::allow_everything();
        limits.max_token_size = MAX_TOKEN_BYTES;
        limits.max_blocks = MAX_BLOCKS;
        // Blocks signed by a third party prove facts this server does not read.
        limits.allow_attenuations_with_external_signatures = false;
        // The steps, facts and iterations bound the work of a check; the time limit of the
        // engine reads a clock, and a busy machine must not turn a good token away.
        let run = AuthorizerLimits {
            max_time: Duration::from_secs(1),
            ..AuthorizerLimits::default()
        };
        // A constant, which every test reads; were it not to read, no token would pass.
        let policy = Policy::try_from(POLICY).map_err(|error| error.to_string());
        Self {
            key: key.0,
            limits,
            run,
            policy,
            revoked: RwLock::new(Arc::new(Revoked::none())),
            cache: Mutex::default(),
            keep: CACHED,
        }
    }

    /// The same checker, keeping at most `most` verified tokens, at least one, rather than
    /// [`CACHED`].
    #[must_use]
    pub fn keeping(mut self, most: usize) -> Self {
        self.keep = most.max(1);
        self
    }

    /// Refuses, from now on, the tokens `revoked` names, and no other: the list replaces
    /// the one before.
    pub fn revoke(&self, revoked: Revoked) {
        *self.revoked.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(revoked);
    }

    /// The list of revoked tokens.
    pub fn revoked(&self) -> Arc<Revoked> {
        Arc::clone(&self.revoked.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// How many verified tokens it keeps: at most [`CACHED`], or what
    /// [`Verifier::keeping`] says.
    pub fn cached(&self) -> usize {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .tokens
            .len()
    }

    /// Checks the token `token`, the text of a header, against `call` at the time `now`.
    ///
    /// # Errors
    ///
    /// [`Refusal::Unauthenticated`] if the token does not read, is not signed by this key,
    /// was changed, is revoked or expired; [`Refusal::Denied`] if it does not allow `call`.
    pub fn check(&self, token: &str, call: &Call<'_>, now: SystemTime) -> Result<Caller, Refusal> {
        self.decide(token, call.target, Need::Op(call.op), now)
    }

    /// Checks the token `token` for a call that manages the users of `target`: of one
    /// repository, or of every one ([`Target::Server`]), at the time `now`. Only the users
    /// right allows it ([`Rights::users`](crate::Rights::users)), as the token's checks
    /// allow: an admin's token holds no such right, and the services that manage users
    /// check for an admin apart.
    ///
    /// # Errors
    ///
    /// As [`Verifier::check`].
    pub fn check_users(
        &self,
        token: &str,
        target: Target<'_>,
        now: SystemTime,
    ) -> Result<Caller, Refusal> {
        self.decide(token, target, Need::Users, now)
    }

    /// The repositories whose users the token `token` manages at the time `now`: those of
    /// its users right that its checks allow, in the order of their names, `*` first if it
    /// covers every repository; none for a token without the right.
    ///
    /// A token narrowed to a repository keeps the right of that repository, if it holds it
    /// by name; the right of every repository, narrowed so, is not given here, and
    /// [`Verifier::check_users`] still allows that repository.
    ///
    /// # Errors
    ///
    /// [`Refusal::Unauthenticated`] if the token is not good, as [`Verifier::check`] says.
    pub fn users_of(
        &self,
        token: &str,
        now: SystemTime,
    ) -> Result<(Caller, Vec<crate::Repos>), Refusal> {
        let verified = self.good(token, seconds(now))?;
        let mut names = verified.users.clone();
        names.sort();
        names.dedup();
        let mut scope = Vec::new();
        for name in names {
            let target = if name == ALL_REPOS {
                Target::Server
            } else {
                Target::Repo(&name)
            };
            match self.decide(token, target, Need::Users, now) {
                Ok(_) => scope.push(if name == ALL_REPOS {
                    crate::Repos::All
                } else {
                    crate::Repos::One(name.clone())
                }),
                Err(Refusal::Denied(_)) => {}
                Err(refusal @ Refusal::Unauthenticated(_)) => return Err(refusal),
            }
        }
        Ok((verified.caller.clone(), scope))
    }

    /// Who the token `token` names, if it is good at the time `now`, whatever it allows:
    /// for a call that checks its rights apart, and the log of a refusal.
    ///
    /// # Errors
    ///
    /// [`Refusal::Unauthenticated`] if the token is not good, as [`Verifier::check`] says.
    pub fn caller(&self, token: &str, now: SystemTime) -> Result<Caller, Refusal> {
        Ok(self.good(token, seconds(now))?.caller.clone())
    }

    /// Checks the token `token` for a call that has the server mint tokens for `target`: for
    /// one repository, or for every one ([`Target::Server`]), at the time `now`. Only the
    /// mint right allows it ([`Rights::mint`](crate::Rights::mint)), as the token's checks
    /// allow: no operation holds it, `admin` neither.
    ///
    /// # Errors
    ///
    /// As [`Verifier::check`].
    pub fn check_mint(
        &self,
        token: &str,
        target: Target<'_>,
        now: SystemTime,
    ) -> Result<Caller, Refusal> {
        self.decide(token, target, Need::Mint, now)
    }

    /// Checks the token `token` for a call on the account of its own user, at the time
    /// `now`: their keys, as the service of users keeps them. Any good token reaches it,
    /// but one its holder narrowed to an operation or a repository, as a token given to a
    /// program is.
    ///
    /// # Errors
    ///
    /// As [`Verifier::check`].
    pub fn check_account(&self, token: &str, now: SystemTime) -> Result<Caller, Refusal> {
        self.decide(token, Target::Server, Need::Account, now)
    }

    /// The token `text`, verified, if it is not revoked and its first block has not
    /// expired at `now`, in seconds since 1970.
    fn good(&self, text: &str, now: u64) -> Result<Arc<Verified>, Refusal> {
        let verified = self.verified(text)?;
        let revoked = self.revoked();
        if verified.ids.iter().any(|id| revoked.contains(id)) {
            return Err(Refusal::Unauthenticated("the token is revoked".to_owned()));
        }
        if verified
            .maker
            .as_ref()
            .is_some_and(|id| revoked.contains(id))
        {
            return Err(Refusal::Unauthenticated(
                "the token that had this token minted is revoked".to_owned(),
            ));
        }
        if now > verified.expires {
            return Err(Refusal::Unauthenticated("the token has expired".to_owned()));
        }
        Ok(verified)
    }

    /// Checks the token `token` for a call that needs `need` of `target`, at `now`.
    fn decide(
        &self,
        token: &str,
        target: Target<'_>,
        need: Need,
        now: SystemTime,
    ) -> Result<Caller, Refusal> {
        let now = seconds(now);
        let verified = self.good(token, now)?;
        let resource = match target {
            Target::Repo(repo) => repo,
            Target::Server => ALL_REPOS,
        };
        if let Some(answer) = verified.answer(resource, need, now) {
            return answer.map(|()| verified.caller.clone());
        }
        let answer = match self.authorize(&verified.token, resource, need, now) {
            Ok(()) => Ok(()),
            // Past a limit, which a busy machine may reach and an idle one not: never kept.
            Err(Failed::Limit(why)) => {
                return Err(Refusal::Unauthenticated(format!(
                    "the token's checks are past what this server runs: {why}"
                )));
            }
            Err(Failed::Denied) => match self.authorize(&verified.token, resource, need, 0) {
                // Allowed earlier, refused now: a time its holder set has passed.
                Ok(()) => Err(Refusal::Unauthenticated("the token has expired".to_owned())),
                Err(Failed::Limit(_)) => return Err(denied(target, need)),
                Err(Failed::Denied) => Err(denied(target, need)),
            },
        };
        verified.keep(resource, need, now, &answer);
        answer.map(|()| verified.caller.clone())
    }

    /// The token `text`, verified: from the cache, or read, its signatures checked, and
    /// kept.
    fn verified(&self, text: &str) -> Result<Arc<Verified>, Refusal> {
        if let Some(verified) = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .tokens
            .get(text)
        {
            return Ok(Arc::clone(verified));
        }
        let unauthenticated =
            |why: String| Refusal::Unauthenticated(format!("the token is not good: {why}"));
        let token = Biscuit::from_base64_with_limits(text, self.key, &self.limits)
            .map_err(|error| unauthenticated(error.to_string()))?;
        let mut authorizer = token
            .authorizer()
            .map_err(|error| unauthenticated(error.to_string()))?;
        let users: Vec<(String,)> = authorizer
            .query_with_limits(
                "found($user) <- user($user) trusting authority",
                self.run.clone(),
            )
            .map_err(|error| unauthenticated(error.to_string()))?;
        let dates: Vec<(SystemTime,)> = authorizer
            .query_with_limits(
                "found($date) <- expires($date) trusting authority",
                self.run.clone(),
            )
            .map_err(|error| unauthenticated(error.to_string()))?;
        let managed: Vec<(String,)> = authorizer
            .query_with_limits(
                "found($repo) <- users($repo) trusting authority",
                self.run.clone(),
            )
            .map_err(|error| unauthenticated(error.to_string()))?;
        let (Some((user,)), Some((expiry,))) = (users.into_iter().next(), dates.into_iter().min())
        else {
            return Err(unauthenticated(
                "it names no user, or no expiry, in its first block".to_owned(),
            ));
        };
        let ids: Vec<Vec<u8>> = token
            .revocation_identifiers()
            .into_iter()
            .take(token.block_count())
            .collect();
        let (by, maker) = self
            .maker(&mut authorizer)
            .map_err(unauthenticated)?
            .unzip();
        let caller = Caller {
            user,
            token: ids.first().map_or_else(String::new, |id| hex(id)),
            by,
        };
        let verified = Arc::new(Verified {
            ids,
            token,
            caller,
            users: managed.into_iter().map(|(repo,)| repo).collect(),
            maker,
            expires: seconds(expiry),
            answers: Mutex::default(),
        });
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if !cache.tokens.contains_key(text) {
            if cache.tokens.len() >= self.keep
                && let Some(oldest) = cache.order.pop_front()
            {
                cache.tokens.remove(&oldest);
            }
            cache.order.push_back(text.into());
            cache.tokens.insert(text.into(), Arc::clone(&verified));
        }
        Ok(verified)
    }

    /// What the first block of the token of `authorizer` says of who had it minted: the
    /// asking token and the agent, and the id of that token as bytes; `None` for a token
    /// nobody had minted.
    fn maker(
        &self,
        authorizer: &mut biscuit_auth::Authorizer,
    ) -> Result<Option<(MintedBy, Vec<u8>)>, String> {
        let makers: Vec<(String,)> = authorizer
            .query_with_limits(
                "found($id) <- minted_by($id) trusting authority",
                self.run.clone(),
            )
            .map_err(|error| error.to_string())?;
        let token = match makers.as_slice() {
            [] => return Ok(None),
            [(token,)] => token.clone(),
            _ => return Err("its first block names two tokens that had it minted".to_owned()),
        };
        let id = crate::revoked::bytes(&token)?;
        let agents: Vec<(String, String, String)> = authorizer
            .query_with_limits(
                "found($model, $id, $program) <- agent($model, $id, $program) trusting authority",
                self.run.clone(),
            )
            .map_err(|error| error.to_string())?;
        let part = |part: String| (!part.is_empty()).then_some(part);
        let agent = agents.into_iter().next().map(|(model, id, program)| Agent {
            model,
            id: part(id),
            program: part(program),
        });
        Ok(Some((MintedBy { token, agent }, id)))
    }

    /// Whether `token` allows a call that needs `need` of `resource`, at `now`, in seconds
    /// since 1970.
    fn authorize(
        &self,
        token: &Biscuit,
        resource: &str,
        need: Need,
        now: u64,
    ) -> Result<(), Failed> {
        let policy = self.policy.clone().map_err(Failed::Limit)?;
        let built = AuthorizerBuilder::new()
            .set_limits(self.run.clone())
            .fact(fact("time", &[Term::Date(now)]))
            .and_then(|builder| builder.fact(fact("resource", &[string(resource)])))
            .and_then(|builder| builder.fact(fact("operation", &[string(need.as_str())])))
            .and_then(|builder| builder.policy(policy))
            .and_then(|builder| builder.build(token));
        let mut authorizer = match built {
            Ok(authorizer) => authorizer,
            Err(error) => return Err(Failed::Limit(error.to_string())),
        };
        match authorizer.authorize() {
            Ok(_) => Ok(()),
            Err(biscuit_auth::error::Token::FailedLogic(_)) => Err(Failed::Denied),
            Err(error) => Err(Failed::Limit(error.to_string())),
        }
    }
}

/// The refusal of a call that needs `need` of `target` to a good token that does not allow
/// it.
fn denied(target: Target<'_>, need: Need) -> Refusal {
    Refusal::Denied(match (need, target) {
        (Need::Op(op), Target::Repo(repo)) => {
            format!("the token does not allow a call that {op}s {repo:?}")
        }
        (Need::Op(op), Target::Server) => {
            format!("the token does not allow a call that needs {op} of the server")
        }
        (Need::Users, Target::Repo(repo)) => {
            format!("the token does not manage the users of {repo:?}")
        }
        (Need::Users, Target::Server) => {
            "the token does not manage the users of every repository".to_owned()
        }
        (Need::Account, _) => "the token is narrowed to calls of repositories: it does not reach \
                               the account of its user"
            .to_owned(),
        (Need::Mint, Target::Repo(repo)) => {
            format!("the token does not mint tokens for {repo:?}")
        }
        (Need::Mint, Target::Server) => {
            "the token does not mint tokens for every repository".to_owned()
        }
    })
}

/// Why the Datalog of a call refused a token.
enum Failed {
    /// The policy was not met, or a check failed.
    Denied,
    /// The engine stopped: past a limit, or on an expression that fails.
    Limit(String),
}

/// `time` in whole seconds since 1970; 0 before.
fn seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use urd_env::RealEnv;

    use super::{ANSWERS, Call, Refusal, Target, Verifier};
    use crate::{Grant, Op, Repos, RootKey};

    /// The second `verifier` keeps the answers of `token` for, and how many it keeps.
    fn kept(verifier: &Verifier, token: &str) -> (u64, usize) {
        let cache = verifier.cache.lock().unwrap();
        let answers = cache.tokens[token].answers.lock().unwrap();
        (answers.second, answers.calls.len())
    }

    #[test]
    fn the_answers_of_a_second_are_kept_up_to_their_bound_and_given_again() {
        let env = RealEnv::new();
        let key = RootKey::generate(&env).unwrap();
        let second = 1_800_000_000;
        let now = UNIX_EPOCH + Duration::from_secs(second);
        let grant = Grant {
            user: "ada".to_owned(),
            repos: Repos::All,
            op: Op::Write,
            expires: now + Duration::from_hours(1),
        };
        let token = key.mint(&env, &grant).unwrap();
        let token = token.as_str();
        let verifier = Verifier::new(key.public());
        let call = |repo| Call {
            target: Target::Repo(repo),
            op: Op::Read,
        };
        let repos: Vec<String> = (0..=ANSWERS).map(|n| format!("r{n}")).collect();
        // The answer of each call is kept for its second, up to the bound.
        for (n, repo) in repos.iter().enumerate() {
            verifier.check(token, &call(repo), now).unwrap();
            assert_eq!(kept(&verifier, token), (second, (n + 1).min(ANSWERS)));
        }
        // An answer kept is given again within its second, without a check: one changed
        // where it is kept is the one given.
        {
            let cache = verifier.cache.lock().unwrap();
            let mut answers = cache.tokens[token].answers.lock().unwrap();
            answers.calls[0].2 = Err(Refusal::Denied("as kept".to_owned()));
        }
        let given = verifier.check(token, &call("r0"), now).unwrap_err();
        assert_eq!(given, Refusal::Denied("as kept".to_owned()));
        // The one past the bound was not kept, and is checked again.
        verifier.check(token, &call(&repos[ANSWERS]), now).unwrap();
        // The next second forgets them all.
        let next = now + Duration::from_secs(1);
        verifier.check(token, &call("r0"), next).unwrap();
        assert_eq!(kept(&verifier, token), (second + 1, 1));
    }
}
