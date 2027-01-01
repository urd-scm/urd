//! Join tokens: what a node joins a cluster with, once.
//!
//! A token is a text: `urdjoin1_`, then 96 characters of URL-safe base64 without padding,
//! of 72 bytes:
//!
//! | Bytes | What |
//! |---|---|
//! | 0–7 | its id, which names its record on the authority's node: not secret on its own |
//! | 8–39 | its secret, 32 random bytes |
//! | 40–71 | the [`Fingerprint`] of the authority's certificate |
//!
//! The authority's node keeps a record of each token it made: the SHA-256 of its secret,
//! never the secret, the roles it gives and when it expires ([`Record`]). A token is
//! checked against its record in this order, the same answer for each failure that does
//! not follow from the secret, so that a caller without the secret learns nothing:
//!
//! 1. the secret: its SHA-256 compared with the record's in constant time, each byte read
//!    whatever the ones before gave (`same`, below);
//! 2. the expiry, by the clock of the environment: a token is refused from the second it
//!    expires;
//! 3. the roles asked: every one must be among those the token gives.
//!
//! Its single use is the store's ([`crate::store::TokenStore`]): the record is taken away,
//! durably, before any certificate is made.
//!
//! **A token is never shown**: its [`Debug`](fmt::Debug) gives its id and fingerprint
//! alone, it has no `Display`, and its secret, and its text, are wiped from memory once
//! dropped. An error that refuses it says why, never what it was.

use std::fmt;
use std::time::SystemTime;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest as _, Sha256};
use urd_env::Env;
use zeroize::Zeroizing;

use crate::authority::Fingerprint;
use crate::node::Roles;

/// What every token's text starts with: the format and its version.
pub const TOKEN_PREFIX: &str = "urdjoin1_";

/// The bytes of a token, encoded.
const TOKEN_BYTES: usize = 8 + 32 + 32;

/// A token's id: its first 8 bytes, which name its record.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TokenId(pub [u8; 8]);

impl fmt::Display for TokenId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::hex(&self.0))
    }
}

impl fmt::Debug for TokenId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TokenId({self})")
    }
}

/// A join token.
pub struct JoinToken {
    id: TokenId,
    secret: Zeroizing<[u8; 32]>,
    fingerprint: Fingerprint,
}

impl fmt::Debug for JoinToken {
    /// Its id and fingerprint alone: never its secret.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinToken")
            .field("id", &self.id)
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

/// A text that is no join token. It holds nothing of the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidToken;

impl fmt::Display for InvalidToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "not a join token: `{TOKEN_PREFIX}` and 96 characters of URL-safe base64"
        )
    }
}

impl std::error::Error for InvalidToken {}

impl JoinToken {
    /// A new token of the authority whose fingerprint is `fingerprint`: an id and a
    /// secret drawn from the randomness of `env`.
    ///
    /// # Errors
    ///
    /// If `env` has no randomness to give.
    pub fn generate<E: Env>(env: &E, fingerprint: Fingerprint) -> std::io::Result<Self> {
        let mut id = [0; 8];
        env.fill_random(&mut id)?;
        let mut secret = Zeroizing::new([0; 32]);
        env.fill_random(secret.as_mut())?;
        Ok(Self {
            id: TokenId(id),
            secret,
            fingerprint,
        })
    }

    /// The token of the text `text`, surrounding white space ignored.
    ///
    /// # Errors
    ///
    /// [`InvalidToken`] if it is not one.
    pub fn parse(text: &str) -> Result<Self, InvalidToken> {
        let body = text.trim().strip_prefix(TOKEN_PREFIX).ok_or(InvalidToken)?;
        if body.len() != 96 {
            return Err(InvalidToken);
        }
        let mut bytes = Zeroizing::new([0; TOKEN_BYTES]);
        let len = URL_SAFE_NO_PAD
            .decode_slice(body, bytes.as_mut())
            .map_err(|_| InvalidToken)?;
        if len != TOKEN_BYTES {
            return Err(InvalidToken);
        }
        let mut id = [0; 8];
        id.copy_from_slice(&bytes[..8]);
        let mut secret = Zeroizing::new([0; 32]);
        secret.copy_from_slice(&bytes[8..40]);
        let mut fingerprint = [0; 32];
        fingerprint.copy_from_slice(&bytes[40..]);
        Ok(Self {
            id: TokenId(id),
            secret,
            fingerprint: Fingerprint(fingerprint),
        })
    }

    /// Its text, wiped from memory once dropped: to give to the node that joins, and to
    /// no log.
    pub fn expose(&self) -> Zeroizing<String> {
        let mut bytes = Zeroizing::new([0; TOKEN_BYTES]);
        bytes[..8].copy_from_slice(&self.id.0);
        bytes[8..40].copy_from_slice(self.secret.as_ref());
        bytes[40..].copy_from_slice(&self.fingerprint.0);
        let mut text = Zeroizing::new(String::with_capacity(TOKEN_PREFIX.len() + 96));
        text.push_str(TOKEN_PREFIX);
        URL_SAFE_NO_PAD.encode_string(bytes.as_ref(), &mut text);
        text
    }

    /// Its id.
    pub fn id(&self) -> TokenId {
        self.id
    }

    /// The fingerprint of the authority it names.
    pub fn fingerprint(&self) -> Fingerprint {
        self.fingerprint
    }

    /// The SHA-256 of its secret, as its record keeps it.
    pub fn secret_hash(&self) -> [u8; 32] {
        Sha256::digest(self.secret.as_ref()).into()
    }
}

/// What the authority's node keeps of a token it made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    /// The SHA-256 of its secret.
    pub secret_hash: [u8; 32],
    /// The roles a node that joins with it may take.
    pub roles: Roles,
    /// When it expires: from this second on, it is refused.
    pub expires: SystemTime,
}

/// Why a token is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// It is for another authority.
    OtherAuthority,
    /// No record has its id: it was never made here, or was used already.
    Unknown,
    /// Its secret is not that of its record.
    WrongSecret,
    /// It expired.
    Expired,
    /// A role asked is not one it gives.
    RolesExceeded {
        /// The roles it gives.
        given: Roles,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OtherAuthority => f.write_str("the token is of another cluster's authority"),
            Self::Unknown | Self::WrongSecret => {
                f.write_str("the token is not one this authority made, or it was used already")
            }
            Self::Expired => f.write_str("the token expired: make another"),
            Self::RolesExceeded { given } => {
                write!(f, "the token gives the roles {given}, and no other")
            }
        }
    }
}

impl std::error::Error for Refusal {}

impl Record {
    /// Checks `token` against the record at `now`, for the roles `asked`, or for every
    /// role it gives if `asked` is empty, in the order the [module](self) says; and gives
    /// the roles the node takes.
    ///
    /// # Errors
    ///
    /// [`Refusal::WrongSecret`], [`Refusal::Expired`] or [`Refusal::RolesExceeded`].
    pub fn check(
        &self,
        token: &JoinToken,
        now: SystemTime,
        asked: Roles,
    ) -> Result<Roles, Refusal> {
        if !same(&token.secret_hash(), &self.secret_hash) {
            return Err(Refusal::WrongSecret);
        }
        if now >= self.expires {
            return Err(Refusal::Expired);
        }
        if asked.is_empty() {
            return Ok(self.roles);
        }
        if !self.roles.covers(asked) {
            return Err(Refusal::RolesExceeded { given: self.roles });
        }
        Ok(asked)
    }
}

/// Whether `a` and `b` are the same, in a time that does not depend on where they differ:
/// every byte is read, and the differences gathered before the one test.
pub(crate) fn same(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut differ = 0;
    for (x, y) in a.iter().zip(b) {
        differ |= x ^ y;
    }
    std::hint::black_box(differ) == 0
}
