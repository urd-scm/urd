//! The tokens of a data folder's server: minted on the folder with its private key, with no
//! server; checked by the server on every call; revoked by a list the server reads again on
//! SIGHUP.
//!
//! A token says who holds it (`--user`), which repositories it reaches (one, or `*` for
//! every one), what it allows (`read`, `write` that also reads, or `admin` that allows
//! everything, the admin service included, when it reaches every repository), and until
//! when. Its holder may narrow it before giving it on, with no server; what the facts are
//! and how a call is checked against them is `urd-auth`'s.
//!
//! **The admin service needs an admin token of every repository**, on the loopback too: the
//! commands `urdd repo create` and `urdd repo list` mint one for themselves, of a few
//! minutes, from the folder's key, when a server holds the folder.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use urd_auth::{Grant, Op, PublicKey, Repos, Token, TokenError, Verifier};
use urd_env::Env;

use crate::folder::{self, FolderError};
use crate::names::{InvalidRepoName, RepoName};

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
}

impl fmt::Display for MintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Folder(error) => write!(f, "{error}"),
            Self::Name(error) => write!(f, "{error}"),
            Self::Lifetime(why) => write!(f, "{why}"),
            Self::Token(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for MintError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Folder(error) => Some(error),
            Self::Name(error) => Some(error),
            Self::Token(error) => Some(error),
            Self::Lifetime(_) => None,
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
    if let Repos::One(name) = repos {
        RepoName::new(name.as_str()).map_err(MintError::Name)?;
    }
    if ttl.is_zero() {
        return Err(MintError::Lifetime("a token needs a lifetime".to_owned()));
    }
    let expires = env
        .now()
        .checked_add(ttl)
        .ok_or_else(|| MintError::Lifetime(format!("a lifetime of {ttl:?} ends past dates")))?;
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

/// What reads the list of revoked tokens of a server's data folder again, so that the
/// server refuses them from its next call: the program does on SIGHUP.
#[derive(Clone)]
pub struct Revocations<E: Env> {
    env: E,
    dir: PathBuf,
    verifier: Arc<Verifier>,
}

impl<E: Env> fmt::Debug for Revocations<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Revocations")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl<E: Env> Revocations<E> {
    /// Reads the list of the data folder `dir` into `verifier`.
    pub(crate) fn new(env: E, dir: &Path, verifier: Arc<Verifier>) -> Self {
        Self {
            env,
            dir: dir.to_path_buf(),
            verifier,
        }
    }

    /// Reads the list again, and makes it the server's: how many ids it holds. A folder
    /// without a list revokes nothing.
    ///
    /// # Errors
    ///
    /// If the list can't be read, or a line is not an id: the list before stays the
    /// server's.
    pub async fn reload(&self) -> Result<usize, FolderError> {
        let revoked = folder::read_revoked(&self.env, &self.dir).await?;
        let len = revoked.len();
        self.verifier.revoke(revoked);
        Ok(len)
    }
}
