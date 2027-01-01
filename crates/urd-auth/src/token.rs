//! Tokens: what a server's key grants in one, and what its holder takes away.

use std::fmt;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use biscuit_auth::builder::{
    Binary, Check, CheckKind, Expression, Op as Ops, Rule, Term, fact, pred, string,
};
use biscuit_auth::{Biscuit, BlockBuilder, UnverifiedBiscuit};
use urd_env::Env;

use crate::key::{RootKey, private_key};

/// What a call does to a repository, and so the most a token allows: each allows what those
/// before it allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Op {
    /// Reads: contents, changesets, refs, trees, history.
    Read,
    /// Writes: contents, changesets, workspaces, refs, tags, the maps of imports.
    Write,
    /// Runs the server or a repository: makes repositories, sets and removes the regions
    /// of a repository, and every call; but a read or a write in a region only for a user
    /// of its people, as every other token.
    Admin,
}

impl Op {
    /// Every operation, from the least to the most.
    pub const ALL: [Self; 3] = [Self::Read, Self::Write, Self::Admin];

    /// Its name in a token's facts: `read`, `write` or `admin`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Admin => "admin",
        }
    }

    /// Whether a token that allows `self` allows a call that needs `needed`.
    pub fn allows(self, needed: Self) -> bool {
        self >= needed
    }
}

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Op {
    type Err = TokenError;

    fn from_str(text: &str) -> Result<Self, TokenError> {
        Self::ALL
            .into_iter()
            .find(|op| op.as_str() == text)
            .ok_or_else(|| TokenError::Invalid {
                why: format!("{text:?} is not an operation: read, write or admin"),
            })
    }
}

/// The repositories a token is for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Repos {
    /// Every repository of the server, written `*`.
    All,
    /// One repository, by its name: whichever repository the call finds by that name, a
    /// repository that takes the name later included.
    One(String),
    /// One repository, by its permanent id, whatever it is named: a repository that takes
    /// one of its names later is never reached (see [`Target::Known`](crate::Target::Known)).
    Id {
        /// The value of the facts: `id:` and the id, in hexadecimal.
        id: String,
        /// Its name when the token was made, which the token carries beside the id for
        /// display alone (`name($id, $name)`): never checked. Empty if unknown.
        name: String,
    },
    /// The repositories the token's own user made, written `+created`: which they are is
    /// asked of the server at each call (see [`People::made`](crate::People::made)), so a
    /// repository made after the token reaches it. Only in a token of written rights.
    Created,
}

impl Repos {
    /// The repository of the permanent id `id`, in hexadecimal, named `name` now.
    pub fn of_id(id: &str, name: &str) -> Self {
        Self::Id {
            id: format!("{ID_PREFIX}{id}"),
            name: name.to_owned(),
        }
    }

    /// Its value in the facts `repo`, `right`, `users`, `mint`, `manage` and `asked`: the
    /// name, `id:` and the id, `*` or `+created`.
    pub fn as_str(&self) -> &str {
        match self {
            Self::All => ALL_REPOS,
            Self::One(name) => name,
            Self::Id { id, .. } => id,
            Self::Created => CREATED_REPOS,
        }
    }
}

impl fmt::Display for Repos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Repos {
    type Err = TokenError;

    /// `*` for every repository, `+created` for those the token's user made, `id:` and an
    /// id for a repository by its id, of no name known, or a repository's name.
    fn from_str(text: &str) -> Result<Self, TokenError> {
        match text {
            "" => Err(TokenError::Invalid {
                why: "an empty name of a repository".to_owned(),
            }),
            ALL_REPOS => Ok(Self::All),
            CREATED_REPOS => Ok(Self::Created),
            id if id.starts_with(ID_PREFIX) => Ok(Self::Id {
                id: id.to_owned(),
                name: String::new(),
            }),
            name => Ok(Self::One(name.to_owned())),
        }
    }
}

/// The value of the facts `repo` and `resource` that stands for every repository.
pub(crate) const ALL_REPOS: &str = "*";

/// The value of the facts `right`, `users`, `mint` and `manage` that stands for the
/// repositories the token's user made: no repository's name starts with `+`.
pub(crate) const CREATED_REPOS: &str = "+created";

/// What starts the value of a repository by its id in the facts: no repository's name holds
/// a `:`.
pub const ID_PREFIX: &str = "id:";

/// What a token grants: the facts of its first block.
///
/// A token of one grant is what an admin mints by hand; one of a user's rights, as a
/// sign-in mints it, is [`Rights`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    /// Who it is for: the name the logs give, and the regions of a repository name.
    pub user: String,
    /// The repositories it is for.
    pub repos: Repos,
    /// The most it allows.
    pub op: Op,
    /// When it expires, to the second: a token is good up to that second, and refused past
    /// it.
    pub expires: SystemTime,
}

/// What a user may do, as a server's list of users says it: what the token of a sign-in
/// grants.
///
/// Its first block holds `user`, a fact `right($repo, $op)` per grant, a fact `users($repo)`
/// per repository whose users it manages, `mint($repo)` per repository it has tokens minted
/// for, `create("*")` if it makes repositories, and `expires` (see the crate's
/// documentation). A grant on [`Repos::Created`] reads at most.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rights {
    /// Who it is for.
    pub user: String,
    /// The most each repository allows: a repository by its name, or every repository. Of
    /// two grants that reach a repository, the larger holds.
    pub grants: Vec<(Repos, Op)>,
    /// The repositories whose users it manages: it makes users, adds and removes their keys,
    /// and grants them those repositories. The right gives no access to a repository: it is
    /// apart from the operations, and an admin's token does not hold it.
    pub users: Vec<Repos>,
    /// The repositories it has the server mint tokens for, for the people of the server: the
    /// right of a service acting for them, such as a forge. As the users right, it gives no
    /// access to a repository and an admin's token does not hold it.
    pub mint: Vec<Repos>,
    /// The repositories it manages: renames, deletes, restores and purges. It gives no
    /// access to a repository; `admin` of a repository holds it there.
    pub manage: Vec<Repos>,
    /// Whether it makes repositories: the create right, held on the server, which gives
    /// nothing else of admin, and an admin's token does not hold it either.
    pub create: bool,
    /// Who asked for it, if a token of the mint right did; `None` for a sign-in's.
    pub by: Option<MintedBy>,
    /// When it expires, to the second.
    pub expires: SystemTime,
}

/// A person's token: who it is for, and how they came to hold it, from which the server
/// reads their rights at each call. It holds no right of its own: what it allows is what
/// the server's people give its user then ([`People`](crate::People)), narrowed by its
/// holders' checks.
///
/// Its first block holds `user`, `key` or the `asked` facts, `minted_by` and `agent` for a
/// minted token, and `expires` (see the crate's documentation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Person {
    /// Who it is for.
    pub user: String,
    /// How they came to hold it.
    pub via: Via,
    /// Who asked for it, for a minted token: required with [`Via::Asked`], refused with
    /// [`Via::Key`].
    pub by: Option<MintedBy>,
    /// When it expires, to the second.
    pub expires: SystemTime,
}

/// How a person came to hold a token, which says how the server reads their rights at each
/// call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Via {
    /// A sign-in with the SSH key of this fingerprint, as `ssh-keygen -l` prints it: the
    /// user's grants within the key's scope, lowered to its cap, as they are at the call.
    Key(String),
    /// A mint at the call of a service acting for people: the user's grants on these
    /// repositories, lowered to `op`, as they are at the call.
    Asked {
        /// The repositories: those asked that the service's mint right covered, each by
        /// its id ([`Repos::Id`]), or by its name in a token minted before ids.
        repos: Vec<Repos>,
        /// The operation asked: `read` or `write`.
        op: Op,
    },
}

/// The token of the mint right that had a token minted, and the agent it said acts: what a
/// minted token carries of how it was made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MintedBy {
    /// The id of the first block of the token that asked, in hexadecimal: revoking that
    /// token revokes the tokens it had minted too.
    pub token: String,
    /// The agent that acts for the user, as the asking service passed it on: declared, never
    /// proven.
    pub agent: Option<Agent>,
}

/// An agent working for a user, as it names itself: its model, its id and its program. A
/// token carries the text it was given; the server checks its form before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
    /// Its model, `provider,family,version`.
    pub model: String,
    /// Its id, if it gave one.
    pub id: Option<String>,
    /// Its program with its version, if it gave one.
    pub program: Option<String>,
}

/// A narrowing a holder adds to a token: each is a check every call must pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Narrowing {
    /// Calls that need at most this operation: [`Op::Read`] makes a token that only reads.
    AtMost(Op),
    /// Calls of this repository only.
    Repo(String),
    /// Calls until this time, to the second, at the latest.
    Until(SystemTime),
}

/// A token, as it travels: the URL-safe base64 of its bytes, which an HTTP header carries as
/// it is.
///
/// A token is a credential: its `Debug` does not show it.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Token(String);

impl Token {
    /// The token as text, for the header of a call.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The same token, narrowed by `narrowings`, in a block of its own: the result allows
    /// what this one allows and passes every one of them. No key is needed, and the server
    /// needs no change.
    ///
    /// # Errors
    ///
    /// [`TokenError::Malformed`] if this token does not read, or is sealed;
    /// [`TokenError::Invalid`] for a time before 1970 or an empty name;
    /// [`TokenError::Random`] if `env` has no randomness to give.
    pub fn narrow<E: Env>(&self, env: &E, narrowings: &[Narrowing]) -> Result<Self, TokenError> {
        let token = UnverifiedBiscuit::from_base64(&self.0).map_err(|error| malformed(&error))?;
        let mut block = BlockBuilder::new();
        for narrowing in narrowings {
            let check = match narrowing {
                Narrowing::AtMost(most) => at_most(*most),
                Narrowing::Repo(name) => {
                    if name.is_empty() {
                        return Err(TokenError::Invalid {
                            why: "an empty name of a repository".to_owned(),
                        });
                    }
                    Some(one_query(
                        vec![pred("resource", &[string(name)])],
                        Vec::new(),
                    ))
                }
                Narrowing::Until(until) => Some(expiry_check(*until)?),
            };
            if let Some(check) = check {
                block = block.check(check).map_err(|error| invalid(&error))?;
            }
        }
        let next = private_key(env).map_err(|error| TokenError::Random(error.to_string()))?;
        let narrowed = token
            .append_with_key(&next, block)
            .map_err(|error| malformed(&error))?;
        Ok(Self(
            narrowed.to_base64().map_err(|error| malformed(&error))?,
        ))
    }

    /// The ids of its blocks, the first block's first, in hexadecimal: what a list of
    /// revoked tokens names. The token's signatures are not checked.
    ///
    /// # Errors
    ///
    /// [`TokenError::Malformed`] if the token does not read.
    pub fn ids(&self) -> Result<Vec<String>, TokenError> {
        let token = UnverifiedBiscuit::from_base64(&self.0).map_err(|error| malformed(&error))?;
        Ok(token
            .revocation_identifiers()
            .iter()
            .take(token.block_count())
            .map(|id| hex(id))
            .collect())
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

impl FromStr for Token {
    type Err = TokenError;

    /// The token that `text` writes, space around it ignored. Only its letters are checked,
    /// so that it can go in a header: whether it reads is for its checker to say.
    fn from_str(text: &str) -> Result<Self, TokenError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(TokenError::Malformed {
                why: "an empty token".to_owned(),
            });
        }
        if let Some(c) = text
            .chars()
            .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '=')))
        {
            return Err(TokenError::Malformed {
                why: format!("{c:?} is not a letter of URL-safe base64"),
            });
        }
        Ok(Self(text.to_owned()))
    }
}

impl RootKey {
    /// A token that grants `grant`, signed by this key.
    ///
    /// # Errors
    ///
    /// [`TokenError::Invalid`] for an empty user or repository name, a repository named
    /// `*`, [`Repos::Created`], or an expiry before 1970; [`TokenError::Random`] if `env`
    /// has no randomness to give.
    pub fn mint<E: Env>(&self, env: &E, grant: &Grant) -> Result<Token, TokenError> {
        check_user(&grant.user)?;
        check_repos(&grant.repos)?;
        if grant.repos == Repos::Created {
            return Err(TokenError::Invalid {
                why: "a grant by hand names its repositories, or every one".to_owned(),
            });
        }
        let expires = date(grant.expires)?;
        let expiry = expiry_check(grant.expires)?;
        let builder = Biscuit::builder()
            .fact(fact("user", &[string(&grant.user)]))
            .and_then(|builder| builder.fact(fact("repo", &[string(grant.repos.as_str())])))
            .and_then(|builder| builder.fact(fact("op", &[string(grant.op.as_str())])))
            .and_then(|builder| builder.fact(fact("expires", &[expires])))
            .and_then(|builder| builder.check(expiry))
            .map_err(|error| invalid(&error))?;
        let builder = with_names(builder, [&grant.repos])?;
        self.sign(env, builder)
    }

    /// A token that grants `rights`, signed by this key: rights written in the token, which
    /// it keeps until it expires.
    ///
    /// # Errors
    ///
    /// As [`RootKey::mint`]: [`TokenError::Invalid`] for an empty user or repository name, a
    /// repository named `*`, a grant on [`Repos::Created`] above `read`, or an expiry before
    /// 1970; [`TokenError::Random`] if `env` has no randomness to give.
    pub fn mint_rights<E: Env>(&self, env: &E, rights: &Rights) -> Result<Token, TokenError> {
        check_user(&rights.user)?;
        for repos in rights
            .grants
            .iter()
            .map(|(repos, _)| repos)
            .chain(&rights.users)
            .chain(&rights.mint)
            .chain(&rights.manage)
        {
            check_repos(repos)?;
        }
        if rights
            .grants
            .iter()
            .any(|(repos, op)| *repos == Repos::Created && *op != Op::Read)
        {
            return Err(TokenError::Invalid {
                why: "a right on the repositories its user made reads at most".to_owned(),
            });
        }
        let expires = date(rights.expires)?;
        let expiry = expiry_check(rights.expires)?;
        let mut builder = Biscuit::builder()
            .fact(fact("user", &[string(&rights.user)]))
            .map_err(|error| invalid(&error))?;
        if rights.create {
            builder = builder
                .fact(fact("create", &[string(ALL_REPOS)]))
                .map_err(|error| invalid(&error))?;
        }
        for (repos, op) in &rights.grants {
            builder = builder
                .fact(fact(
                    "right",
                    &[string(repos.as_str()), string(op.as_str())],
                ))
                .map_err(|error| invalid(&error))?;
        }
        for repos in &rights.users {
            builder = builder
                .fact(fact("users", &[string(repos.as_str())]))
                .map_err(|error| invalid(&error))?;
        }
        for repos in &rights.mint {
            builder = builder
                .fact(fact("mint", &[string(repos.as_str())]))
                .map_err(|error| invalid(&error))?;
        }
        for repos in &rights.manage {
            builder = builder
                .fact(fact("manage", &[string(repos.as_str())]))
                .map_err(|error| invalid(&error))?;
        }
        if let Some(by) = &rights.by {
            builder = minted_by(builder, by)?;
        }
        let named = rights.grants.iter().map(|(repos, _)| repos);
        let named = named
            .chain(&rights.users)
            .chain(&rights.mint)
            .chain(&rights.manage);
        let builder = with_names(builder, named)?
            .fact(fact("expires", &[expires]))
            .and_then(|builder| builder.check(expiry))
            .map_err(|error| invalid(&error))?;
        self.sign(env, builder)
    }

    /// A token of `person`, signed by this key: what a sign-in gives a user, and what a
    /// service acting for people has the server mint for one. It holds no right: the server
    /// reads the person's at each call.
    ///
    /// # Errors
    ///
    /// [`TokenError::Invalid`] for an empty user or fingerprint; no repository asked, an
    /// empty one or `*`; `admin` asked; a mint without who asked, or a sign-in with one; an
    /// expiry before 1970. [`TokenError::Random`] if `env` has no randomness to give.
    pub fn mint_person<E: Env>(&self, env: &E, person: &Person) -> Result<Token, TokenError> {
        check_user(&person.user)?;
        let expires = date(person.expires)?;
        let expiry = expiry_check(person.expires)?;
        let invalid_as = |why: &str| TokenError::Invalid {
            why: why.to_owned(),
        };
        let mut builder = Biscuit::builder()
            .fact(fact("user", &[string(&person.user)]))
            .map_err(|error| invalid(&error))?;
        match (&person.via, &person.by) {
            (Via::Key(fingerprint), None) => {
                if fingerprint.is_empty() {
                    return Err(invalid_as("a sign-in's token names the key that signed"));
                }
                builder = builder
                    .fact(fact("key", &[string(fingerprint)]))
                    .map_err(|error| invalid(&error))?;
            }
            (Via::Asked { repos, op }, Some(by)) => {
                if repos.is_empty() {
                    return Err(invalid_as(
                        "a minted token is asked for one repository or more",
                    ));
                }
                if *op == Op::Admin {
                    return Err(invalid_as("a minted token never allows admin"));
                }
                for repo in repos {
                    if matches!(repo, Repos::All | Repos::Created) {
                        return Err(invalid_as(
                            "a minted token is asked for repositories by their ids or names",
                        ));
                    }
                    check_repos(repo)?;
                    builder = builder
                        .fact(fact("asked", &[string(repo.as_str()), string(op.as_str())]))
                        .map_err(|error| invalid(&error))?;
                }
                builder = with_names(builder, repos)?;
                builder = minted_by(builder, by)?;
            }
            (Via::Key(_), Some(_)) => {
                return Err(invalid_as("a sign-in's token is asked for by nobody"));
            }
            (Via::Asked { .. }, None) => {
                return Err(invalid_as(
                    "a minted token names the token that asked for it",
                ));
            }
        }
        let builder = builder
            .fact(fact("expires", &[expires]))
            .and_then(|builder| builder.check(expiry))
            .map_err(|error| invalid(&error))?;
        self.sign(env, builder)
    }

    /// The token of the first block `builder`, signed by this key.
    fn sign<E: Env>(
        &self,
        env: &E,
        builder: biscuit_auth::builder::BiscuitBuilder,
    ) -> Result<Token, TokenError> {
        let next = private_key(env).map_err(|error| TokenError::Random(error.to_string()))?;
        let token = builder
            .build_with_key_pair(
                self.private(),
                biscuit_auth::datalog::SymbolTable::new(),
                &next,
            )
            .map_err(|error| invalid(&error))?;
        Ok(Token(token.to_base64().map_err(|error| invalid(&error))?))
    }
}

/// `builder`, with a fact `name($id, $name)` for each repository of `repos` by its id whose
/// name is known: for display alone, never checked.
fn with_names<'a>(
    mut builder: biscuit_auth::builder::BiscuitBuilder,
    repos: impl IntoIterator<Item = &'a Repos>,
) -> Result<biscuit_auth::builder::BiscuitBuilder, TokenError> {
    for repo in repos {
        if let Repos::Id { id, name } = repo
            && !name.is_empty()
        {
            builder = builder
                .fact(fact("name", &[string(id), string(name)]))
                .map_err(|error| invalid(&error))?;
        }
    }
    Ok(builder)
}

/// `builder`, with the facts of `by`: `minted_by($id)`, and `agent($model, $id, $program)`
/// if an agent acts, an empty text for a part it did not give.
fn minted_by(
    builder: biscuit_auth::builder::BiscuitBuilder,
    by: &MintedBy,
) -> Result<biscuit_auth::builder::BiscuitBuilder, TokenError> {
    crate::revoked::bytes(&by.token)
        .ok()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| TokenError::Invalid {
            why: format!("{:?} is not the id of a token", by.token),
        })?;
    let mut builder = builder
        .fact(fact("minted_by", &[string(&by.token)]))
        .map_err(|error| invalid(&error))?;
    if let Some(agent) = &by.agent {
        if agent.model.is_empty() {
            return Err(TokenError::Invalid {
                why: "an agent with no model".to_owned(),
            });
        }
        let part = |part: &Option<String>| string(part.as_deref().unwrap_or_default());
        builder = builder
            .fact(fact(
                "agent",
                &[string(&agent.model), part(&agent.id), part(&agent.program)],
            ))
            .map_err(|error| invalid(&error))?;
    }
    Ok(builder)
}

/// Why a token could not be made, narrowed or read.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TokenError {
    /// The token does not read.
    Malformed {
        /// What is wrong with it.
        why: String,
    },
    /// A value a token can't hold.
    Invalid {
        /// Which, and why.
        why: String,
    },
    /// The environment had no randomness to give, for the key of the token's next block.
    Random(String),
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed { why } => write!(f, "the token does not read: {why}"),
            Self::Invalid { why } => write!(f, "{why}"),
            Self::Random(why) => write!(f, "no randomness for a token: {why}"),
        }
    }
}

impl std::error::Error for TokenError {}

/// Checks that `user` names a user.
fn check_user(user: &str) -> Result<(), TokenError> {
    if user.is_empty() {
        return Err(TokenError::Invalid {
            why: "an empty user".to_owned(),
        });
    }
    Ok(())
}

/// Checks that a repository `repos` names is one: a name not empty, nor `*` or `+created`
/// itself, nor an id's; an id of hexadecimal digits after `id:`.
fn check_repos(repos: &Repos) -> Result<(), TokenError> {
    match repos {
        Repos::One(name)
            if name.is_empty()
                || name == ALL_REPOS
                || name == CREATED_REPOS
                || name.starts_with(ID_PREFIX) =>
        {
            Err(TokenError::Invalid {
                why: format!("{name:?} is not the name of a repository"),
            })
        }
        Repos::Id { id, .. }
            if id.strip_prefix(ID_PREFIX).is_none_or(|hex| {
                hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit())
            }) =>
        {
            Err(TokenError::Invalid {
                why: format!("{id:?} is not the id of a repository"),
            })
        }
        _ => Ok(()),
    }
}

/// A token that does not read, for the reason `error`.
fn malformed(error: &biscuit_auth::error::Token) -> TokenError {
    TokenError::Malformed {
        why: error.to_string(),
    }
}

/// A token that could not be built, for the reason `error`.
fn invalid(error: &biscuit_auth::error::Token) -> TokenError {
    TokenError::Invalid {
        why: error.to_string(),
    }
}

/// The Datalog date of `time`, to the second.
pub(crate) fn date(time: SystemTime) -> Result<Term, TokenError> {
    let since = time
        .duration_since(UNIX_EPOCH)
        .map_err(|_| TokenError::Invalid {
            why: "a time before 1970".to_owned(),
        })?;
    Ok(Term::Date(since.as_secs()))
}

/// `check if time($time), $time <= until`.
fn expiry_check(until: SystemTime) -> Result<Check, TokenError> {
    let until = date(until)?;
    Ok(one_query(
        vec![pred("time", &[Term::Variable("time".to_owned())])],
        vec![Expression {
            ops: vec![
                Ops::Value(Term::Variable("time".to_owned())),
                Ops::Value(until),
                Ops::Binary(Binary::LessOrEqual),
            ],
        }],
    ))
}

/// The check that a call needs at most `most`: none for [`Op::Admin`], which allows every
/// call.
fn at_most(most: Op) -> Option<Check> {
    if most == Op::Admin {
        return None;
    }
    Some(Check {
        queries: Op::ALL
            .into_iter()
            .filter(|op| most.allows(*op))
            .map(|op| query(vec![pred("operation", &[string(op.as_str())])], Vec::new()))
            .collect(),
        kind: CheckKind::One,
    })
}

/// A check of one query: `check if <predicates>, <expressions>`.
fn one_query(
    predicates: Vec<biscuit_auth::builder::Predicate>,
    expressions: Vec<Expression>,
) -> Check {
    Check {
        queries: vec![query(predicates, expressions)],
        kind: CheckKind::One,
    }
}

/// The query of a check: a rule whose head is not used.
fn query(predicates: Vec<biscuit_auth::builder::Predicate>, expressions: Vec<Expression>) -> Rule {
    let head: &[Term] = &[];
    Rule::new(pred("query", head), predicates, expressions, Vec::new())
}

/// `bytes` in lowercase hexadecimal.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use fmt::Write as _;
    let mut text = String::with_capacity(2 * bytes.len());
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}
