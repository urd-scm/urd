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
use crate::token::{ALL_REPOS, Agent, ID_PREFIX, MintedBy, Op, Via, hex};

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
/// mints; the manage right of the resource, or `admin` of it, for a call that manages it;
/// the create right, for a call that makes a repository; or the account of the token's
/// user. A right on `+created` reaches the resource if the checker adds the fact
/// `made($resource)`: the token's user made it.
///
/// A repository the checker knows the id of has two facts `resource`: the name the call
/// gave, and `id:` with its id ([`Target::Known`]); a right reaches it by either.
///
/// An operation allows itself and those below it, and `admin` allows `manage`; neither
/// `users`, `mint`, `create` nor `account` is below `admin`.
const POLICY: &str = r#"allow if user($user), op($have), operation($need), repo($repo), resource($resource), ($repo == "*" || $repo == $resource), ($have == $need || ($have == "admin" && ($need == "write" || $need == "read" || $need == "manage")) || ($have == "write" && $need == "read"))
    or user($user), right($repo, $have), operation($need), resource($resource), ($repo == "*" || $repo == $resource), ($have == $need || ($have == "admin" && ($need == "write" || $need == "read" || $need == "manage")) || ($have == "write" && $need == "read"))
    or user($user), right("+created", $have), made($resource), operation($need), resource($resource), ($have == $need || ($have == "write" && $need == "read"))
    or user($user), users($repo), operation("users"), resource($resource), ($repo == "*" || $repo == $resource)
    or user($user), users("+created"), made($resource), operation("users"), resource($resource)
    or user($user), mint($repo), operation("mint"), resource($resource), ($repo == "*" || $repo == $resource)
    or user($user), mint("+created"), made($resource), operation("mint"), resource($resource)
    or user($user), manage($repo), operation("manage"), resource($resource), ($repo == "*" || $repo == $resource)
    or user($user), manage("+created"), made($resource), operation("manage"), resource($resource)
    or user($user), create("*"), operation("create"), resource("*")
    or user($user), operation("account"), resource("*")"#;

/// The policy of a person's token (see the crate's documentation): what the server's
/// people give its user at the call, in the facts `right_now` and `users_now` it adds, or
/// the account of the token's user. No fact of the token gives a right. `admin` allows
/// `manage`, as in [`POLICY`].
const PERSON_POLICY: &str = r#"allow if user($user), right_now($repo, $have), operation($need), resource($resource), ($repo == "*" || $repo == $resource), ($have == $need || ($have == "admin" && ($need == "write" || $need == "read" || $need == "manage")) || ($have == "write" && $need == "read"))
    or user($user), users_now($repo), operation("users"), resource($resource), ($repo == "*" || $repo == $resource)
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
    /// To make a repository: `create`.
    Create,
    /// To rename, delete, restore or purge a repository: `manage`.
    Manage,
}

impl Need {
    /// Its value in the fact `operation`.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Op(op) => op.as_str(),
            Self::Users => "users",
            Self::Account => "account",
            Self::Mint => "mint",
            Self::Create => "create",
            Self::Manage => "manage",
        }
    }
}

/// What a call is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target<'a> {
    /// A repository, by its name.
    Repo(&'a str),
    /// A repository the server found by the name the call gave, `name`, of the permanent id
    /// `id`, in hexadecimal: a fact of `id:<id>` reaches it whatever it is named, and a fact
    /// of a name reaches it by that name alone.
    Known {
        /// The name the call gave: the repository's, or one it had.
        name: &'a str,
        /// Its id.
        id: &'a str,
    },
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

/// What a server knows of its people at each call: the rights of a person's token
/// ([`Person`](crate::Person)) as they are then, which a [`Verifier`] reads
/// ([`Verifier::with_people`]).
pub trait People: Send + Sync {
    /// A number that changes after each change of the people, once [`People::rights`] gives
    /// what it changed: rights read after this gave a number hold until it gives another.
    /// A checker keeps the rights it read, and the answers it gave, for as long.
    fn version(&self) -> u64;

    /// What `user` may do now through `via`: for a sign-in, the user's grants within the
    /// key's scope, lowered to its cap; for a mint, the user's grants on the repositories
    /// asked, lowered to the operation asked. A grant of a repository by its id
    /// ([`Repos::Id`](crate::Repos::Id)) reaches the calls of that id, whatever they name it.
    ///
    /// # Errors
    ///
    /// [`Gone`] if the user, or the key of the sign-in, is no longer the server's, or the
    /// user can't be read.
    fn rights(&self, user: &str, via: &Via) -> Result<Held, Gone>;

    /// Whether `user` made the repository `repo`, as the server records who made each: what
    /// a right on [`Repos::Created`](crate::Repos::Created) reaches. `repo` is the name the
    /// call gave, or `id:` and the id of a repository the server found ([`Target::Known`]).
    /// Read with [`People::version`] as the rights are.
    fn made(&self, user: &str, repo: &str) -> bool;
}

/// What a person may do at a call, as the server's [`People`] say it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Held {
    /// The most each repository allows: a repository by its name, or every repository. Of
    /// two that reach a repository, the larger holds.
    pub grants: Vec<(crate::Repos, Op)>,
    /// The repositories whose users the person manages.
    pub users: Vec<crate::Repos>,
}

/// Why a person's token holds nothing any more.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gone {
    /// The server has no such user.
    User,
    /// The user no longer holds the key of the sign-in.
    Key,
    /// The user's record can't be read.
    Unread,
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
    /// The names its first block gives beside ids (`name($id, $name)`), for display.
    names: BTreeMap<String, String>,
    /// The id of the token that had it minted, if one did: listed as revoked, it revokes
    /// this one.
    maker: Option<Vec<u8>>,
    /// The expiry of its first block, in seconds since 1970.
    expires: u64,
    /// How its person came to hold it, for a person's token: its rights are read at each
    /// call.
    via: Option<Via>,
    /// The rights of its person as last read, and the version of the people they were read
    /// at.
    live: Mutex<Option<(u64, Read)>>,
    /// Whether one of its rights is on the repositories its user made (`+created`), which
    /// the people say at each call.
    created: bool,
    /// The answers of its checks in the last second it was checked in.
    answers: Mutex<Answers>,
}

/// The answers of the checks of a token in one second. A check runs on the token's facts,
/// the call's, the time in whole seconds and, for a person's token, the rights its people
/// give, alone: so an answer holds for the same call within its second and the version of
/// the people, and for no other: kept, it spares the next calls the engine. Revocation is
/// not among them: it is looked at on every call.
#[derive(Default)]
struct Answers {
    /// The second, since 1970.
    second: u64,
    /// The version of the people, for a person's token; 0 for another.
    version: u64,
    /// The resource, with the id of the repository if the checker knew it, and what each
    /// call needs, and its answer.
    calls: Vec<(Resource, Need, Result<(), Refusal>)>,
}

/// The resource of a call as its answer is kept: the name, and the id's fact if the checker
/// knew the repository's id, so that an answer for a name is never given for another
/// repository that takes it within the second.
type Resource = (Box<str>, Option<Box<str>>);

impl Verified {
    /// The answer kept for a call that needs `need` of `resource`, of the id `id` if known,
    /// in the second `now` and the version `version` of the people.
    fn answer(
        &self,
        (resource, id): (&str, Option<&str>),
        need: Need,
        now: u64,
        version: u64,
    ) -> Option<Result<(), Refusal>> {
        let answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        if answers.second != now || answers.version != version {
            return None;
        }
        answers
            .calls
            .iter()
            .find(|((kept, kept_id), kept_need, _)| {
                **kept == *resource && kept_id.as_deref() == id && *kept_need == need
            })
            .map(|(_, _, answer)| answer.clone())
    }

    /// Keeps `answer` for a call that needs `need` of `resource`, in the second `now` and
    /// the version `version` of the people: the answers of another second or version are
    /// forgotten, and past [`ANSWERS`] a new one is not kept.
    fn keep(
        &self,
        (resource, id): (&str, Option<&str>),
        need: Need,
        (now, version): (u64, u64),
        answer: &Result<(), Refusal>,
    ) {
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        if answers.second != now || answers.version != version {
            answers.second = now;
            answers.version = version;
            answers.calls.clear();
        }
        if answers.calls.len() < ANSWERS {
            answers
                .calls
                .push(((resource.into(), id.map(Into::into)), need, answer.clone()));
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
    /// The policy of a person's token, read so too.
    person_policy: Result<Policy, String>,
    /// What gives a person's token its rights at each call: none refuses every one.
    people: Option<Arc<dyn People>>,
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
        let person_policy = Policy::try_from(PERSON_POLICY).map_err(|error| error.to_string());
        Self {
            key: key.0,
            limits,
            run,
            policy,
            person_policy,
            people: None,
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

    /// The same checker, which reads the rights of a person's token from `people` at each
    /// call. Without them, it refuses every person's token.
    #[must_use]
    pub fn with_people(mut self, people: Arc<dyn People>) -> Self {
        self.people = Some(people);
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
    /// covers every repository, [`Repos::Created`](crate::Repos::Created) for those its user
    /// made, which the caller asks the server's records of, and [`Repos::Id`](crate::Repos::Id)
    /// for one by its id, with the name the token gives beside it, which the caller reads
    /// the current name of; none for a token without the right.
    ///
    /// A token narrowed to a repository keeps the right of that repository, if it holds it
    /// by name; the right of every repository, narrowed so, is not given here, nor that of a
    /// repository by its id, and [`Verifier::check_users`] still allows that repository.
    ///
    /// # Errors
    ///
    /// [`Refusal::Unauthenticated`] if the token is not good, as [`Verifier::check`] says.
    pub fn users_of(
        &self,
        token: &str,
        now: SystemTime,
    ) -> Result<(Caller, Vec<crate::Repos>), Refusal> {
        let (verified, live) = self.good(token, seconds(now))?;
        let mut repos: Vec<crate::Repos> = match &live {
            Some((_, held)) => held.users.clone(),
            None => verified
                .users
                .iter()
                .filter_map(|repo| named(repo, &verified.names).ok())
                .collect(),
        };
        repos.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        repos.dedup_by(|a, b| a.as_str() == b.as_str());
        let mut scope = Vec::new();
        for repo in repos {
            let target = match &repo {
                crate::Repos::All => Target::Server,
                // A repository by its id, of no name: allowed unless the token is narrowed
                // to repositories by name.
                crate::Repos::Id { id, .. } => Target::Known {
                    name: "",
                    id: id.strip_prefix(ID_PREFIX).unwrap_or(id),
                },
                // `+created` stands for itself here, as no repository is named so: allowed
                // unless the token is narrowed to repositories by name.
                repo => Target::Repo(repo.as_str()),
            };
            match self.decide(token, target, Need::Users, now) {
                Ok(_) => scope.push(repo),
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
        Ok(self.good(token, seconds(now))?.0.caller.clone())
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

    /// Checks the token `token` for a call that makes a repository, at the time `now`. Only
    /// the create right allows it ([`Rights::create`](crate::Rights::create)), as the
    /// token's checks allow: no operation holds it, `admin` neither.
    ///
    /// # Errors
    ///
    /// As [`Verifier::check`].
    pub fn check_create(&self, token: &str, now: SystemTime) -> Result<Caller, Refusal> {
        self.decide(token, Target::Server, Need::Create, now)
    }

    /// Checks the token `token` for a call that manages `target`: renames, deletes, restores
    /// or purges it, at the time `now`. The manage right allows it
    /// ([`Rights::manage`](crate::Rights::manage)), and `admin` of the repository, as the
    /// token's checks allow: no other operation holds it, and it reads nothing.
    ///
    /// # Errors
    ///
    /// As [`Verifier::check`].
    pub fn check_manage(
        &self,
        token: &str,
        target: Target<'_>,
        now: SystemTime,
    ) -> Result<Caller, Refusal> {
        self.decide(token, target, Need::Manage, now)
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
    /// expired at `now`, in seconds since 1970; and for a person's token, the rights its
    /// person holds now, with the version of the people they hold for.
    fn good(&self, text: &str, now: u64) -> Result<(Arc<Verified>, Live), Refusal> {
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
        let live = self.live(&verified)?;
        Ok((verified, live))
    }

    /// The rights the person of `verified` holds now, as the people say, with the version
    /// of the people they hold for: those read before if the people are the same since;
    /// `None` for a token that is no person's.
    ///
    /// # Errors
    ///
    /// [`Refusal::Unauthenticated`] if the person is gone, or this checker reads no people.
    fn live(&self, verified: &Verified) -> Result<Live, Refusal> {
        let Some(via) = &verified.via else {
            return Ok(None);
        };
        let people = self.people.as_ref().ok_or_else(|| {
            Refusal::Unauthenticated(
                "the token is a person's, and this checker reads no people to give it rights"
                    .to_owned(),
            )
        })?;
        let user = &verified.caller.user;
        // Read before the rights: rights read after it hold for it.
        let version = people.version();
        let mut live = verified.live.lock().unwrap_or_else(PoisonError::into_inner);
        let read = match &*live {
            Some((at, read)) if *at == version => read.clone(),
            _ => {
                let read = people.rights(user, via).map(Arc::new);
                *live = Some((version, read.clone()));
                read
            }
        };
        drop(live);
        let gone = |gone| {
            Refusal::Unauthenticated(match (gone, via) {
                (Gone::User, _) => format!("the server no longer has the user {user:?}"),
                (Gone::Key, Via::Key(key)) => format!(
                    "the user {user:?} no longer holds the key {key}: sign in with one of its keys"
                ),
                (Gone::Key, Via::Asked { .. }) => {
                    format!("the user {user:?} no longer holds the key of the token")
                }
                (Gone::Unread, _) => {
                    format!("the server can't read the user {user:?}: its admin can tell why")
                }
            })
        };
        read.map(|held| Some((version, held))).map_err(gone)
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
        let (verified, live) = self.good(token, now)?;
        // The name the call gave, and the fact of the id of the repository it found, if the
        // caller knew it: a right reaches the call by either.
        let (resource, id) = match target {
            // No repository's name is an id's text: such a name reaches nothing a right of
            // that id reaches.
            Target::Repo(repo) if repo.starts_with(ID_PREFIX) => {
                return Err(denied(target, need));
            }
            Target::Repo(repo) => (repo, None),
            Target::Known { name, id } => (name, Some(format!("{ID_PREFIX}{id}"))),
            Target::Server => (ALL_REPOS, None),
        };
        let id = id.as_deref();
        // What the people say of the repositories the token's user made, if one of its
        // rights is on them, by the id if known: the answer holds for their version.
        let made = match (&self.people, verified.created) {
            (Some(people), true) => {
                let version = people.version();
                let made = people.made(&verified.caller.user, id.unwrap_or(resource));
                Some((version, made))
            }
            _ => None,
        };
        let version = live
            .as_ref()
            .map(|(version, _)| *version)
            .or(made.map(|(version, _)| version))
            .unwrap_or(0);
        if let Some(answer) = verified.answer((resource, id), need, now, version) {
            return answer.map(|()| verified.caller.clone());
        }
        let held = live.as_ref().map(|(_, held)| &**held);
        let call = Asked {
            resource,
            id,
            need,
            held,
            made: made.is_some_and(|(_, made)| made),
        };
        let answer = match self.authorize(&verified.token, call, now) {
            Ok(()) => Ok(()),
            // Past a limit, which a busy machine may reach and an idle one not: never kept.
            Err(Failed::Limit(why)) => {
                return Err(Refusal::Unauthenticated(format!(
                    "the token's checks are past what this server runs: {why}"
                )));
            }
            Err(Failed::Denied) => match self.authorize(&verified.token, call, 0) {
                // Allowed earlier, refused now: a time its holder set has passed.
                Ok(()) => Err(Refusal::Unauthenticated("the token has expired".to_owned())),
                Err(Failed::Limit(_)) => return Err(denied(target, need)),
                Err(Failed::Denied) => Err(denied(target, need)),
            },
        };
        verified.keep((resource, id), need, (now, version), &answer);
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
        let names = self.names(&mut authorizer).map_err(unauthenticated)?;
        let via = self.via(&mut authorizer, &names).map_err(unauthenticated)?;
        let created = self.created(&mut authorizer).map_err(unauthenticated)?;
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
            names,
            maker,
            expires: seconds(expiry),
            via,
            live: Mutex::default(),
            created,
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

    /// Whether the first block of the token of `authorizer` holds a right on the
    /// repositories its user made: `right`, `users`, `mint` or `manage` of `+created`.
    fn created(&self, authorizer: &mut biscuit_auth::Authorizer) -> Result<bool, String> {
        for rule in [
            "found($op) <- right($repo, $op), $repo == \"+created\" trusting authority",
            "found($repo) <- users($repo), $repo == \"+created\" trusting authority",
            "found($repo) <- mint($repo), $repo == \"+created\" trusting authority",
            "found($repo) <- manage($repo), $repo == \"+created\" trusting authority",
        ] {
            let found: Vec<(String,)> = authorizer
                .query_with_limits(rule, self.run.clone())
                .map_err(|error| error.to_string())?;
            if !found.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The names the first block of the token of `authorizer` gives beside ids, by the fact
    /// of each id.
    fn names(
        &self,
        authorizer: &mut biscuit_auth::Authorizer,
    ) -> Result<BTreeMap<String, String>, String> {
        let names: Vec<(String, String)> = authorizer
            .query_with_limits(
                "found($id, $name) <- name($id, $name) trusting authority",
                self.run.clone(),
            )
            .map_err(|error| error.to_string())?;
        Ok(names.into_iter().collect())
    }

    /// How the person of the token of `authorizer` came to hold it, as its first block says:
    /// the key of a sign-in, or what a mint asked, each repository by its id with the name
    /// `names` gives beside it, or by its name; `None` for a token that is no person's.
    fn via(
        &self,
        authorizer: &mut biscuit_auth::Authorizer,
        names: &BTreeMap<String, String>,
    ) -> Result<Option<Via>, String> {
        let keys: Vec<(String,)> = authorizer
            .query_with_limits(
                "found($key) <- key($key) trusting authority",
                self.run.clone(),
            )
            .map_err(|error| error.to_string())?;
        let asked: Vec<(String, String)> = authorizer
            .query_with_limits(
                "found($repo, $op) <- asked($repo, $op) trusting authority",
                self.run.clone(),
            )
            .map_err(|error| error.to_string())?;
        match (keys.as_slice(), asked.as_slice()) {
            ([], []) => Ok(None),
            ([(key,)], []) => Ok(Some(Via::Key(key.clone()))),
            ([], [(_, op), ..]) => {
                if asked.iter().any(|(_, other)| other != op) {
                    return Err("its first block asks two operations".to_owned());
                }
                let op = op
                    .parse()
                    .map_err(|error: crate::TokenError| error.to_string())?;
                let mut repos: Vec<String> = asked.into_iter().map(|(repo, _)| repo).collect();
                repos.sort();
                let repos = repos
                    .iter()
                    .map(|repo| named(repo, names))
                    .collect::<Result<_, _>>()?;
                Ok(Some(Via::Asked { repos, op }))
            }
            _ => Err("its first block names two keys, or a key and what a mint asked".to_owned()),
        }
    }

    /// Whether `token` allows the call `asked`, at `now`, in seconds since 1970.
    fn authorize(&self, token: &Biscuit, asked: Asked<'_>, now: u64) -> Result<(), Failed> {
        let Asked {
            resource,
            id,
            need,
            held,
            made,
        } = asked;
        let policy = match held {
            Some(_) => self.person_policy.clone(),
            None => self.policy.clone(),
        };
        let policy = policy.map_err(Failed::Limit)?;
        let built = AuthorizerBuilder::new()
            .set_limits(self.run.clone())
            .fact(fact("time", &[Term::Date(now)]))
            .and_then(|builder| builder.fact(fact("resource", &[string(resource)])))
            .and_then(|builder| match id {
                Some(id) => builder.fact(fact("resource", &[string(id)])),
                None => Ok(builder),
            })
            .and_then(|builder| builder.fact(fact("operation", &[string(need.as_str())])))
            .and_then(|builder| {
                if made {
                    builder.fact(fact("made", &[string(resource)]))
                } else {
                    Ok(builder)
                }
            })
            .and_then(|builder| held_facts(builder, held, (resource, id)))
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

/// The repositories `text` names in a fact of a token, an id with the name `names` gives
/// beside it.
fn named(text: &str, names: &BTreeMap<String, String>) -> Result<crate::Repos, String> {
    match text.parse::<crate::Repos>() {
        Ok(crate::Repos::Id { id, .. }) => Ok(crate::Repos::Id {
            name: names.get(&id).cloned().unwrap_or_default(),
            id,
        }),
        read => read.map_err(|error| error.to_string()),
    }
}

/// What a person's token holds at a call, read when it was checked: `None` for a token
/// that is no person's.
type Live = Option<(u64, Arc<Held>)>;

/// A call, as the policy is asked of it.
#[derive(Clone, Copy)]
struct Asked<'a> {
    /// The repository it is for, by the name the call gave, or `*` for the server.
    resource: &'a str,
    /// The fact of the id of the repository, `id:<id>`, if the caller knew it.
    id: Option<&'a str>,
    /// What it needs.
    need: Need,
    /// What a person's token holds at the call; `None` for another.
    held: Option<&'a Held>,
    /// Whether the token's user made the resource, as the people say: for a token with a
    /// right on `+created`.
    made: bool,
}

/// What the people said of a person's token when last asked.
type Read = Result<Arc<Held>, Gone>;

/// `builder`, with the facts of what a person `held` that reach `resource`, by its name or
/// the fact of its id: a `right_now($repo, $op)` per grant of it or of every repository, a
/// `users_now($repo)` so for the users right. None for a token that is no person's.
fn held_facts(
    mut builder: AuthorizerBuilder,
    held: Option<&Held>,
    (resource, id): (&str, Option<&str>),
) -> Result<AuthorizerBuilder, biscuit_auth::error::Token> {
    let Some(held) = held else {
        return Ok(builder);
    };
    let reaches = |repo: &crate::Repos| {
        let repo = repo.as_str();
        repo == ALL_REPOS || repo == resource || Some(repo) == id
    };
    for (repo, op) in held.grants.iter().filter(|(repo, _)| reaches(repo)) {
        builder = builder.fact(fact(
            "right_now",
            &[string(repo.as_str()), string(op.as_str())],
        ))?;
    }
    for repo in held.users.iter().filter(|repo| reaches(repo)) {
        builder = builder.fact(fact("users_now", &[string(repo.as_str())]))?;
    }
    Ok(builder)
}

/// The refusal of a call that needs `need` of `target` to a good token that does not allow
/// it.
fn denied(target: Target<'_>, need: Need) -> Refusal {
    let repo = match target {
        Target::Repo(repo) | Target::Known { name: repo, .. } => Some(repo),
        Target::Server => None,
    };
    Refusal::Denied(match (need, repo) {
        (Need::Op(op), Some(repo)) => {
            format!("the token does not allow a call that {op}s {repo:?}")
        }
        (Need::Op(op), None) => {
            format!("the token does not allow a call that needs {op} of the server")
        }
        (Need::Users, Some(repo)) => {
            format!("the token does not manage the users of {repo:?}")
        }
        (Need::Users, None) => "the token does not manage the users of every repository".to_owned(),
        (Need::Account, _) => "the token is narrowed to calls of repositories: it does not reach \
                               the account of its user"
            .to_owned(),
        (Need::Mint, Some(repo)) => {
            format!("the token does not mint tokens for {repo:?}")
        }
        (Need::Mint, None) => "the token does not mint tokens for every repository".to_owned(),
        (Need::Create, _) => "the token does not make repositories".to_owned(),
        (Need::Manage, Some(repo)) => format!(
            "the token does not manage {repo:?}: it neither renames, deletes, restores nor \
             purges it"
        ),
        (Need::Manage, None) => "the token does not manage every repository".to_owned(),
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
