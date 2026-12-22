//! The root key pair of a server: the private half signs tokens, the public half checks
//! them.
//!
//! Both are Ed25519 keys, written as text the way Biscuit's tools write them: the private
//! key `ed25519-private/` and its 32 bytes in hexadecimal, the public key `ed25519/` and
//! its 32 bytes.

use std::fmt;
use std::io;
use std::str::FromStr;

use biscuit_auth::{Algorithm, PrivateKey};
use urd_env::Env;

/// The bytes of an Ed25519 key.
const KEY_BYTES: usize = 32;

/// The private key of a server: whoever holds it makes tokens the server accepts.
///
/// Its `Debug` shows the public key only.
#[derive(Clone)]
pub struct RootKey {
    key: PrivateKey,
}

impl RootKey {
    /// A new key, drawn from the randomness of `env`.
    ///
    /// # Errors
    ///
    /// If `env` has no randomness to give.
    pub fn generate<E: Env>(env: &E) -> io::Result<Self> {
        Ok(Self {
            key: private_key(env)?,
        })
    }

    /// The key that `text` writes, as [`RootKey::to_text`] writes it; space around it is
    /// ignored.
    ///
    /// # Errors
    ///
    /// [`KeyError`] if `text` is not an Ed25519 private key.
    pub fn from_text(text: &str) -> Result<Self, KeyError> {
        let hex = text
            .trim()
            .strip_prefix("ed25519-private/")
            .ok_or_else(|| KeyError("not an Ed25519 private key".to_owned()))?;
        let bytes = from_hex(hex)?;
        let key = PrivateKey::from_bytes(&bytes, Algorithm::Ed25519)
            .map_err(|error| KeyError(error.to_string()))?;
        Ok(Self { key })
    }

    /// The key as text: `ed25519-private/` and its bytes in hexadecimal, with no line end.
    pub fn to_text(&self) -> String {
        self.key.to_prefixed_string()
    }

    /// The public half, which checks the tokens this key signs.
    pub fn public(&self) -> PublicKey {
        PublicKey(self.key.public())
    }

    /// The key that signs.
    pub(crate) fn private(&self) -> &PrivateKey {
        &self.key
    }
}

impl fmt::Debug for RootKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RootKey")
            .field("public", &self.public().to_string())
            .finish_non_exhaustive()
    }
}

/// The public key of a server: all a checker of its tokens needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PublicKey(pub(crate) biscuit_auth::PublicKey);

impl fmt::Display for PublicKey {
    /// `ed25519/` and the key's bytes in hexadecimal.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ed25519/{}", self.0.to_bytes_hex())
    }
}

impl FromStr for PublicKey {
    type Err = KeyError;

    /// The key that `text` writes, as `Display` writes it; space around it is ignored.
    fn from_str(text: &str) -> Result<Self, KeyError> {
        let hex = text
            .trim()
            .strip_prefix("ed25519/")
            .ok_or_else(|| KeyError("not an Ed25519 public key".to_owned()))?;
        let bytes = from_hex(hex)?;
        biscuit_auth::PublicKey::from_bytes(&bytes, Algorithm::Ed25519)
            .map(Self)
            .map_err(|error| KeyError(error.to_string()))
    }
}

/// A key that does not read: what is wrong with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyError(pub String);

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the key does not read: {}", self.0)
    }
}

impl std::error::Error for KeyError {}

/// A new Ed25519 private key, from the randomness of `env`.
pub(crate) fn private_key<E: Env>(env: &E) -> io::Result<PrivateKey> {
    let mut seed = [0_u8; KEY_BYTES];
    env.fill_random(&mut seed)?;
    let key = PrivateKey::from_bytes(&seed, Algorithm::Ed25519)
        .map_err(|error| io::Error::other(error.to_string()));
    seed.fill(0);
    key
}

/// The 32 bytes that `hex` writes, two hexadecimal digits each.
fn from_hex(hex: &str) -> Result<[u8; KEY_BYTES], KeyError> {
    let digits = hex.as_bytes();
    if digits.len() != 2 * KEY_BYTES {
        return Err(KeyError(format!(
            "{} hexadecimal digits, where a key has {}",
            digits.len(),
            2 * KEY_BYTES
        )));
    }
    let mut bytes = [0_u8; KEY_BYTES];
    for (byte, [high, low]) in bytes.iter_mut().zip(digits.as_chunks::<2>().0) {
        *byte = digit(*high)? << 4 | digit(*low)?;
    }
    Ok(bytes)
}

/// The value of the hexadecimal digit `c`.
pub(crate) fn digit(c: u8) -> Result<u8, KeyError> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => Err(KeyError(format!(
            "{:?} is not a hexadecimal digit",
            char::from(c)
        ))),
    }
}
