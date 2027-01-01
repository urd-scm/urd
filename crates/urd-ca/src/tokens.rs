//! The records of join tokens, on the authority's node: `authority/tokens/` in the
//! cluster's directory.
//!
//! A token's record is the file `<id>.token`, private, written whole and synced before the
//! token is given to anyone ([`TokenStore::mint`]):
//!
//! ```toml
//! secret_sha256 = "<64 hexadecimal digits>"
//! roles = "meta,store"
//! expires = 1767229200
//! ```
//!
//! **A token is used once.** A join checks it against its record first ([`TokenStore::check`]:
//! the authority, then as [`crate::token`] says), then takes its record away
//! ([`TokenStore::consume`]): renamed to `<id>.used`, and the directory synced, before the
//! node's certificate is made. The rename is the one point two joins with one token meet:
//! the second finds no record and is refused. A failure before the certificate is made
//! loses the token, never gives it twice: a crash that undoes a rename not yet durable
//! undoes a join that made no certificate.
//!
//! A new token sweeps the records of used tokens, and of tokens that expired, away.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use toml::de::{DeTable, DeValue};
use urd_env::{EntryKind, Env, Fs};

use crate::authority::Fingerprint;
use crate::node::Roles;
use crate::store::{
    Files, MAX_FILE, StoreError, invalid, io_at, make_private_dirs, read_file, seconds, time_of,
    write_whole,
};
use crate::token::{JoinToken, Record, Refusal, TokenId};

/// The directory of the records, in the authority's.
const TOKENS_DIR: &str = "tokens";

/// The longest a token may last: seven days.
pub const MAX_TOKEN_TTL: Duration = Duration::from_hours(24 * 7);

/// Why a token could not be made, or was refused.
#[derive(Debug)]
#[non_exhaustive]
pub enum TokenError {
    /// The token is refused.
    Refused(Refusal),
    /// A record could not be read or written.
    Store(StoreError),
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(refusal) => write!(f, "{refusal}"),
            Self::Store(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for TokenError {}

impl From<StoreError> for TokenError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// What a token's check gives, for its consumption: its id and the roles the node takes.
#[derive(Debug, PartialEq, Eq)]
pub struct Granted {
    id: TokenId,
    roles: Roles,
}

impl Granted {
    /// The roles the node takes.
    pub fn roles(&self) -> Roles {
        self.roles
    }
}

/// The records of the join tokens of the authority whose fingerprint is `fingerprint`.
#[derive(Clone, Debug)]
pub struct TokenStore<E: Env> {
    env: E,
    dir: PathBuf,
    fingerprint: Fingerprint,
}

impl<E: Env> Files<E> {
    /// The records of the join tokens of the authority whose fingerprint is `fingerprint`.
    pub fn tokens(&self, fingerprint: Fingerprint) -> TokenStore<E> {
        TokenStore {
            env: self.env.clone(),
            dir: self.authority_dir().join(TOKENS_DIR),
            fingerprint,
        }
    }
}

impl<E: Env> TokenStore<E> {
    /// A new token, which gives the roles `roles` to the node that joins with it, once,
    /// until `ttl` from now by the clock of the environment: its record written and synced
    /// first. The records of used and expired tokens are swept away.
    ///
    /// # Errors
    ///
    /// [`StoreError::Invalid`] if `roles` is empty or `ttl` zero or longer than
    /// [`MAX_TOKEN_TTL`]; [`StoreError::Io`] if the disk fails or the environment has no
    /// randomness.
    pub async fn mint(&self, roles: Roles, ttl: Duration) -> Result<JoinToken, StoreError> {
        if roles.is_empty() {
            return Err(invalid(&self.dir, "a token gives one role or more"));
        }
        if ttl.is_zero() || ttl > MAX_TOKEN_TTL {
            return Err(invalid(
                &self.dir,
                "a token lasts from a second to seven days",
            ));
        }
        let token = JoinToken::generate(&self.env, self.fingerprint)
            .map_err(io_at("draw a token for", &self.dir))?;
        let now = self.env.now();
        let text = format!(
            "# A join token of the cluster: the SHA-256 of its secret, never the secret; the \
             roles it gives; when it expires.\n\
             secret_sha256 = \"{hash}\"\n\
             roles = \"{roles}\"\n\
             expires = {expires}\n",
            hash = crate::hex(&token.secret_hash()),
            expires = seconds(now + ttl),
        );
        let (fs, dir, path) = (
            self.env.fs().clone(),
            self.dir.clone(),
            self.record(token.id(), "token"),
        );
        self.env
            .blocking(move || {
                make_private_dirs(&fs, &dir)?;
                sweep(&fs, &dir, now);
                write_whole(&fs, &path, text.as_bytes(), true)
            })
            .await?;
        Ok(token)
    }

    /// Checks `token` for the roles `asked`, every role it gives if empty: of this
    /// authority, of a record not used, then as [`crate::token`] says. Nothing changes: a
    /// token checked is still to [consume](Self::consume).
    ///
    /// # Errors
    ///
    /// [`TokenError::Refused`] if it is refused; [`TokenError::Store`] if its record can't
    /// be read, or does not read.
    pub async fn check(&self, token: &JoinToken, asked: Roles) -> Result<Granted, TokenError> {
        if token.fingerprint() != self.fingerprint {
            return Err(TokenError::Refused(Refusal::OtherAuthority));
        }
        let path = self.record(token.id(), "token");
        let (fs, at) = (self.env.fs().clone(), path.clone());
        let Some(bytes) = self
            .env
            .blocking(move || read_file(&fs, &at, MAX_FILE))
            .await
            .map_err(io_at("read", &path))?
        else {
            return Err(TokenError::Refused(Refusal::Unknown));
        };
        let record = parse_record(&bytes).map_err(|why| invalid(&path, why))?;
        let roles = record
            .check(token, self.env.now(), asked)
            .map_err(TokenError::Refused)?;
        Ok(Granted {
            id: token.id(),
            roles,
        })
    }

    /// Uses the token `granted` checked: its record renamed away and the directory synced,
    /// as the [module](self) says, before the caller makes a certificate.
    ///
    /// # Errors
    ///
    /// [`TokenError::Refused`] with [`Refusal::Unknown`] if another join used it
    /// meanwhile; [`TokenError::Store`] if the disk fails: the token is then refused too,
    /// and may be lost.
    pub async fn consume(&self, granted: Granted) -> Result<Roles, TokenError> {
        let (from, to) = (
            self.record(granted.id, "token"),
            self.record(granted.id, "used"),
        );
        let (fs, dir) = (self.env.fs().clone(), self.dir.clone());
        self.env
            .blocking(move || match fs.rename(&from, &to) {
                Ok(()) => fs
                    .sync_dir(&dir)
                    .map_err(|error| TokenError::Store(io_at("sync", &dir)(error))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    Err(TokenError::Refused(Refusal::Unknown))
                }
                Err(error) => Err(TokenError::Store(io_at("use", &from)(error))),
            })
            .await?;
        Ok(granted.roles)
    }

    /// The file of the record of the token `id`, ending in `ending`.
    fn record(&self, id: TokenId, ending: &str) -> PathBuf {
        self.dir.join(format!("{id}.{ending}"))
    }
}

/// Removes the records of used tokens from `dir`, and those of tokens expired at `now`, as
/// far as it can: a record left is swept at the next token.
fn sweep<F: Fs>(fs: &F, dir: &Path, now: std::time::SystemTime) {
    let Ok(entries) = fs.read_dir(dir) else {
        return;
    };
    for entry in entries
        .into_iter()
        .filter(|entry| entry.kind == EntryKind::File)
    {
        let path = dir.join(&entry.name);
        let name = entry.name.to_string_lossy();
        let expired = || {
            read_file(fs, &path, MAX_FILE)
                .ok()
                .flatten()
                .and_then(|bytes| parse_record(&bytes).ok())
                .is_some_and(|record| record.expires <= now)
        };
        let gone = name.ends_with(".used") || (name.ends_with(".token") && expired());
        if gone {
            let _ = fs.remove_file(&path);
        }
    }
}

/// The record of the text `bytes`.
fn parse_record(bytes: &[u8]) -> Result<Record, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "not UTF-8 text".to_owned())?;
    let table = DeTable::parse(text).map_err(|error| format!("not TOML: {}", error.message()))?;
    let (mut hash, mut roles, mut expires) = (None, None, None);
    for (name, value) in table.get_ref() {
        let name: &str = name.get_ref();
        match (name, value.get_ref()) {
            ("secret_sha256", DeValue::String(text)) => hash = Some(hash_of(text)?),
            ("roles", DeValue::String(text)) => {
                roles = Some(
                    text.parse::<Roles>()
                        .map_err(|error| format!("roles: {error}"))?,
                );
            }
            ("expires", DeValue::Integer(n)) => expires = Some(time_of(name, n)?),
            ("secret_sha256" | "roles" | "expires", _) => {
                return Err(format!("{name}: not of its kind"));
            }
            _ => return Err(format!("{name}: unknown key")),
        }
    }
    Ok(Record {
        secret_hash: hash.ok_or("secret_sha256: missing")?,
        roles: roles.ok_or("roles: missing")?,
        expires: expires.ok_or("expires: missing")?,
    })
}

/// The hash of the 64 hexadecimal digits `text`.
fn hash_of(text: &str) -> Result<[u8; 32], String> {
    let wrong = || "secret_sha256: not 64 hexadecimal digits".to_owned();
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(wrong());
    }
    let mut hash = [0; 32];
    for (byte, pair) in hash.iter_mut().zip(text.as_bytes().chunks(2)) {
        let pair = std::str::from_utf8(pair).map_err(|_| wrong())?;
        *byte = u8::from_str_radix(pair, 16).map_err(|_| wrong())?;
    }
    Ok(hash)
}
