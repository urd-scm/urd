//! The tokens of a data folder's server: minted on the folder with its private key, with no
//! server; checked by the server on every call; revoked by their ids in the registry
//! (`urdd token revoke`), which every node refuses from the answer on.
//!
//! A token says who holds it (`--user`), which repositories it reaches (one, or `*` for
//! every one), what it allows (`read`, `write` that also reads, or `admin` that allows
//! everything, the admin service included, when it reaches every repository), and until
//! when. Its holder may narrow it before giving it on, with no server; what the facts are
//! and how a call is checked against them is `urd-auth`'s.
//!
//! **A token of the mint right** (`--op mint`, [`mint_right`]) is for a service that acts
//! for people, such as a forge: on the repositories it names, one or more (`--repo` for
//! each, `*` for every one), it has the server mint a token for a user, of that user's own
//! grants there, reading or writing, for 15 minutes at most ([`crate::minting`]). It allows
//! nothing else: no operation holds the right, and it holds no operation. Revoking it
//! revokes the tokens it had minted.
//!
//! **A token of the create right** (`--op create`) makes repositories with their first
//! grants (`urd.repos.v1.Repos/Create`), each recorded as made by the token's user, and
//! allows nothing else: no operation holds the right, `admin` neither. It reaches no
//! repository. The repositories its user made are `+created`: `--repo +created` gives
//! `read`, the users right (`--op users`) or the mint right on those its user made then and
//! later, read at each call. `--op` repeats, so that one token holds the rights of a
//! service that makes repositories and acts for people on them, such as a forge:
//! `--op create --op read --op users --op mint --repo +created`.
//!
//! **A token of the manage right** (`--op manage`) renames, deletes, restores and purges
//! the repositories it names, `*` for every one, `+created` for those its user made, in the
//! trash too; it allows nothing else. `admin` holds it: an admin of a repository manages it.
//!
//! **A repository is named by its id**: `urdd token mint --repo <NAME>` writes the id the
//! registry gives the name ([`by_id`]), with the name beside it, so that the token
//! reaches the repository by its new name after a rename, and never another repository that
//! takes its old name. A name no repository has is refused. A token minted with a name
//! before repositories had ids reaches what that name reaches.
//!
//! **The admin service needs an admin token of every repository**, on the loopback too: the
//! commands `urdd repo create` and `urdd repo list` mint one for themselves, of a few
//! minutes, from the folder's key, when a server holds the folder.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use urd_auth::{Grant, Op, PublicKey, Repos, Rights, Token, TokenError};
use urd_env::Env;

use crate::copies::Copies;
use crate::folder::{self, FolderError};
use crate::names::{InvalidRepoName, RepoName};
use crate::registry::Registry;

/// The longest lifetime [`parse_ttl`] reads: ten years, past which a token is no lifetime's.
pub const MAX_TTL: Duration = Duration::from_hours(24 * 366 * 10);

/// Why a token was not minted.
#[derive(Debug)]
#[non_exhaustive]
pub enum MintError {
    /// The data folder's key could not be read.
    Folder(FolderError),
    /// The name of the repository is not one.
    Name(InvalidRepoName),
    /// The lifetime is none, or ends past what a date holds.
    Lifetime(String),
    /// The token could not be made: an empty user, or no randomness.
    Token(TokenError),
    /// No live repository has the name: a token names a repository by its id, so the
    /// repository is made first.
    Unknown(String),
}

impl fmt::Display for MintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Folder(error) => write!(f, "{error}"),
            Self::Name(error) => write!(f, "{error}"),
            Self::Lifetime(why) => write!(f, "{why}"),
            Self::Token(error) => write!(f, "{error}"),
            Self::Unknown(name) => write!(
                f,
                "no repository is named {name:?}: a token names a repository by its id, so \
                 make the repository first"
            ),
        }
    }
}

impl std::error::Error for MintError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Folder(error) => Some(error),
            Self::Name(error) => Some(error),
            Self::Token(error) => Some(error),
            Self::Lifetime(_) | Self::Unknown(_) => None,
        }
    }
}

/// The public key of the data folder `dir`: what checks its tokens.
///
/// # Errors
///
/// If the folder's key can't be read.
pub async fn public_key<E: Env>(env: &E, dir: &Path) -> Result<PublicKey, FolderError> {
    Ok(folder::read_key(env, dir).await?.public())
}

/// What `urdd token mint` makes a token allow: an operation, the users right, the mint
/// right, or the create right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Allows {
    /// An operation, on one repository, on every one, or for `read` on those the token's
    /// user made.
    Op(Op),
    /// The users right, on one repository or more: it manages their users, granting `read`
    /// and `write` at most (the service `urd.users.v1.Users`).
    Users,
    /// The mint right, on one repository or more: a service acting for people, such as a
    /// forge, has the server mint their tokens there (see [`crate::minting`]). It allows
    /// nothing else.
    Mint,
    /// The create right: it makes repositories, and allows nothing else.
    Create,
    /// The manage right, on one repository or more: it renames, deletes, restores and
    /// purges them, and allows nothing else. `admin` holds it.
    Manage,
}

impl FromStr for Allows {
    type Err = TokenError;

    /// `read`, `write`, `admin`, `users`, `mint`, `create` or `manage`.
    fn from_str(text: &str) -> Result<Self, TokenError> {
        match text {
            "users" => Ok(Self::Users),
            "mint" => Ok(Self::Mint),
            "create" => Ok(Self::Create),
            "manage" => Ok(Self::Manage),
            op => op.parse().map(Self::Op).map_err(|_| TokenError::Invalid {
                why: format!(
                    "{text:?} is not what a token allows: read, write, admin, users, mint, \
                     create or manage"
                ),
            }),
        }
    }
}

/// A token of the data folder `dir`, for `user`, of `repos`, allowing `op`, for `ttl` from
/// the time of `env`.
///
/// # Errors
///
/// [`MintError`]: the folder's key can't be read, the name of the repository is not one,
/// `ttl` is zero or too long, or `user` is empty.
pub async fn mint<E: Env>(
    env: &E,
    dir: &Path,
    user: &str,
    repos: &Repos,
    op: Op,
    ttl: Duration,
) -> Result<Token, MintError> {
    check_repos(repos)?;
    let expires = expiry(env, ttl)?;
    let key = folder::read_key(env, dir)
        .await
        .map_err(MintError::Folder)?;
    key.mint(
        env,
        &Grant {
            user: user.to_owned(),
            repos: repos.clone(),
            op,
            expires,
        },
    )
    .map_err(MintError::Token)
}

/// A token of the data folder `dir`, for `user`, of the mint right of `repos`, for `ttl`
/// from the time of `env`: what a service acting for people holds, to have the server mint
/// their tokens on those repositories, and nothing else.
///
/// # Errors
///
/// As [`mint`]; and [`MintError::Token`] for no repository.
pub async fn mint_right<E: Env>(
    env: &E,
    dir: &Path,
    user: &str,
    repos: &[Repos],
    ttl: Duration,
) -> Result<Token, MintError> {
    mint_allowing(env, dir, user, &[Allows::Mint], repos, ttl).await
}

/// A token of the data folder `dir`, for `user`, allowing each of `allows`, for `ttl` from
/// the time of `env`: an operation, on the one repository of `repos`; the users right and
/// the mint right, on each of `repos`; the create right, which reaches no repository. One
/// token of several rights, as a service that makes repositories and acts for people on
/// them holds.
///
/// # Errors
///
/// As [`mint`]; and [`MintError::Token`] for two operations, an operation that does not
/// reach one repository, a right that reaches none, or nothing allowed.
pub async fn mint_allowing<E: Env>(
    env: &E,
    dir: &Path,
    user: &str,
    allows: &[Allows],
    repos: &[Repos],
    ttl: Duration,
) -> Result<Token, MintError> {
    let invalid = |why: &str| {
        Err(MintError::Token(TokenError::Invalid {
            why: why.to_owned(),
        }))
    };
    let ops: Vec<Op> = allows
        .iter()
        .filter_map(|allowed| match allowed {
            Allows::Op(op) => Some(*op),
            _ => None,
        })
        .collect();
    let reaching = allows.iter().any(|allowed| *allowed != Allows::Create);
    match (ops.as_slice(), repos.len()) {
        _ if allows.is_empty() => return invalid("a token allows something: give an --op"),
        ([_, _, ..], _) => return invalid("a token allows one operation of read, write and admin"),
        ([op], count) if count != 1 => {
            return invalid(&format!(
                "a token that allows {op} reaches one repository, `*` or `+created`: give one \
                 --repo"
            ));
        }
        _ if reaching && repos.is_empty() => {
            return invalid(
                "the users right, the mint right and the manage right are given on one \
                 repository or more",
            );
        }
        _ if !reaching && !repos.is_empty() => {
            return invalid("the create right reaches no repository: give no --repo");
        }
        _ => {}
    }
    repos.iter().try_for_each(check_repos)?;
    let expires = expiry(env, ttl)?;
    let key = folder::read_key(env, dir)
        .await
        .map_err(MintError::Folder)?;
    let given = |right| {
        if allows.contains(&right) {
            repos.to_vec()
        } else {
            Vec::new()
        }
    };
    let rights = Rights {
        user: user.to_owned(),
        grants: ops
            .iter()
            .flat_map(|op| repos.iter().map(|repo| (repo.clone(), *op)))
            .collect(),
        users: given(Allows::Users),
        mint: given(Allows::Mint),
        manage: given(Allows::Manage),
        create: allows.contains(&Allows::Create),
        by: None,
        expires,
    };
    key.mint_rights(env, &rights).map_err(MintError::Token)
}

/// `repos`, each repository named by its name there named by its id, with its name, as the
/// records of the data folder `dir` say: what `urdd token mint` writes, so that the token
/// reaches the repository by any of its names, and never another repository that takes one
/// of them. `*` and `+created` are left as they are.
///
/// The records are read as they are on the disk, whether a server holds the folder or not:
/// each is written whole, by a rename.
///
/// # Errors
///
/// [`MintError::Name`] for a name that is not one; [`MintError::Unknown`] for one no live
/// repository has; [`MintError::Folder`] if the records can't be read.
pub async fn by_id<E: Env>(env: &E, dir: &Path, repos: &[Repos]) -> Result<Vec<Repos>, MintError> {
    if !repos.iter().any(|repo| matches!(repo, Repos::One(_))) {
        return Ok(repos.to_vec());
    }
    let registry = Registry::load(env, dir).await.map_err(MintError::Folder)?;
    repos
        .iter()
        .map(|repo| match repo {
            Repos::One(name) => {
                RepoName::new(name.as_str()).map_err(MintError::Name)?;
                let entry = registry
                    .found(name)
                    .ok_or_else(|| MintError::Unknown(name.clone()))?;
                Ok(Repos::of_id(&entry.record.id.to_string(), name))
            }
            other => Ok(other.clone()),
        })
        .collect()
}

/// Checks that `repos` is `*`, `+created`, the name of a repository, or an id with a name.
fn check_repos(repos: &Repos) -> Result<(), MintError> {
    match repos {
        Repos::One(name) | Repos::Id { name, .. } => {
            RepoName::new(name.as_str()).map_err(MintError::Name)?;
        }
        _ => {}
    }
    Ok(())
}

/// When a token made now for `ttl` expires, by the time of `env`.
fn expiry<E: Env>(env: &E, ttl: Duration) -> Result<std::time::SystemTime, MintError> {
    if ttl.is_zero() {
        return Err(MintError::Lifetime("a token needs a lifetime".to_owned()));
    }
    env.now()
        .checked_add(ttl)
        .ok_or_else(|| MintError::Lifetime(format!("a lifetime of {ttl:?} ends past dates")))
}

/// Why a lifetime does not read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TtlError(pub String);

impl fmt::Display for TtlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: a lifetime is numbers each followed by s, m, h or d, such as 90s, 8h or 1d12h",
            self.0
        )
    }
}

impl std::error::Error for TtlError {}

/// The lifetime `text`: whole numbers each followed by a unit, `s`, `m`, `h` or `d`, added
/// up, such as `90s`, `30m`, `8h`, `7d` or `1d12h`; neither zero nor past [`MAX_TTL`].
///
/// # Errors
///
/// [`TtlError`] if it does not read so.
pub fn parse_ttl(text: &str) -> Result<Duration, TtlError> {
    let bad = |why: &str| TtlError(format!("{text:?}: {why}"));
    let mut total: u64 = 0;
    let mut number: Option<u64> = None;
    for letter in text.chars() {
        if let Some(digit) = letter.to_digit(10) {
            number = Some(
                number
                    .unwrap_or(0)
                    .checked_mul(10)
                    .and_then(|n| n.checked_add(u64::from(digit)))
                    .ok_or_else(|| bad("too long"))?,
            );
            continue;
        }
        let unit: u64 = match letter {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            _ => return Err(bad("not a unit")),
        };
        let value = number
            .take()
            .ok_or_else(|| bad("a unit without a number"))?;
        total = value
            .checked_mul(unit)
            .and_then(|seconds| total.checked_add(seconds))
            .ok_or_else(|| bad("too long"))?;
    }
    if number.is_some() {
        return Err(bad("a number without a unit"));
    }
    let ttl = Duration::from_secs(total);
    if ttl.is_zero() {
        return Err(bad("no time"));
    }
    if ttl > MAX_TTL {
        return Err(bad("too long"));
    }
    Ok(ttl)
}

/// What reads the revoked tokens of a server again: the program does on SIGHUP. They are
/// in the registry, in the directory, since this version: `urdd token revoke` revokes a
/// token, through the server, which refuses it from the answer on, on every node. A file
/// of revoked tokens of an older version is imported once, then read no more.
#[derive(Clone)]
pub struct Revocations {
    copies: Arc<Copies>,
    dir: PathBuf,
}

impl fmt::Debug for Revocations {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Revocations")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl Revocations {
    /// The revoked tokens of `copies`, of the data folder `dir`.
    pub(crate) fn new(copies: Arc<Copies>, dir: &Path) -> Self {
        Self {
            copies,
            dir: dir.to_path_buf(),
        }
    }

    /// Reads the revoked tokens again from the directory: how many there are.
    ///
    /// # Errors
    ///
    /// If the directory can't be read: the tokens revoked before stay so.
    pub async fn reload(&self) -> Result<usize, FolderError> {
        self.copies
            .sync()
            .await
            .map_err(|error| FolderError::Invalid {
                file: self.dir.join(urd_ca::store::CLUSTER_DIR),
                why: error.to_string(),
            })?;
        Ok(self.copies.view(|view| view.revoked().count()))
    }
}
