//! Keys: Ed25519, for the authority and for every node.
//!
//! A key is drawn from the randomness of the environment ([`Env::fill_random`]), so that
//! a simulation draws the same keys from the same seed: its 32 bytes are the seed of the
//! key, which RFC 8032 derives the key from. It is kept as PKCS#8 (RFC 5958), the form TLS
//! and the PEM file `PRIVATE KEY` take: the document of an Ed25519 key is a constant
//! prefix of 16 bytes, RFC 8410 §7's, then the seed; the certificate generator reads it
//! back, with `ring`, and gives its public half.
//!
//! **A private key is never shown.** Its [`Debug`](fmt::Debug) gives its public half
//! alone, no error holds its bytes, and its bytes, and the text of its PEM, are wiped from
//! memory once dropped.

use std::fmt;
use std::io;

use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use urd_env::Env;
use zeroize::Zeroizing;

use crate::pem;

/// The PKCS#8 document of an Ed25519 key, up to its seed (RFC 8410 §7): a sequence of the
/// version 0, the algorithm `id-Ed25519` (1.3.101.112) and an octet string that holds the
/// seed's octet string of 32 bytes.
const PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

/// Why a key can't be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyError(pub(crate) &'static str);

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for KeyError {}

/// The public half of an Ed25519 key: a point of the curve, of small order none.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PublicKey([u8; 32]);

impl PublicKey {
    /// The key whose 32 bytes are `bytes`, as RFC 8032 encodes one.
    ///
    /// # Errors
    ///
    /// [`KeyError`] if they are not 32, encode no point of the curve, or a point of small
    /// order, which a signature made by no one checks against.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, KeyError> {
        let bytes: [u8; 32] = bytes
            .try_into()
            .map_err(|_| KeyError("an Ed25519 public key is 32 bytes"))?;
        let key = ed25519_dalek::VerifyingKey::from_bytes(&bytes)
            .map_err(|_| KeyError("not a point of the curve of Ed25519"))?;
        if key.is_weak() {
            return Err(KeyError("a point of small order: no key"));
        }
        Ok(Self(bytes))
    }

    /// Its 32 bytes.
    pub const fn to_bytes(self) -> [u8; 32] {
        self.0
    }

    /// Its `SubjectPublicKeyInfo`, as a certificate holds it: the algorithm `id-Ed25519`
    /// and the key's bytes.
    pub fn subject_public_key_info(&self) -> Vec<u8> {
        rcgen::PublicKeyData::subject_public_key_info(self)
    }
}

impl rcgen::PublicKeyData for PublicKey {
    fn der_bytes(&self) -> &[u8] {
        &self.0
    }

    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ED25519
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", crate::hex(&self.0))
    }
}

/// An Ed25519 private key, with its public half.
pub struct SecretKey {
    pkcs8: Zeroizing<Vec<u8>>,
    public: PublicKey,
}

impl SecretKey {
    /// A new key, from 32 bytes drawn from the randomness of `env`.
    ///
    /// # Errors
    ///
    /// If `env` has no randomness to give.
    pub fn generate<E: Env>(env: &E) -> io::Result<Self> {
        let mut seed = Zeroizing::new([0; 32]);
        env.fill_random(seed.as_mut())?;
        Self::from_seed(&seed).map_err(io::Error::other)
    }

    /// The key whose seed is `seed`.
    fn from_seed(seed: &[u8; 32]) -> Result<Self, KeyError> {
        let mut der = Zeroizing::new(Vec::with_capacity(PKCS8_PREFIX.len() + seed.len()));
        der.extend_from_slice(&PKCS8_PREFIX);
        der.extend_from_slice(seed);
        Self::from_pkcs8(der)
    }

    /// The key of the PKCS#8 document `der`: an Ed25519 key, or an error.
    fn from_pkcs8(der: Zeroizing<Vec<u8>>) -> Result<Self, KeyError> {
        let pair = pair_of(&der)?;
        let public = PublicKey::from_bytes(pair.public_key_raw())?;
        Ok(Self { pkcs8: der, public })
    }

    /// The key of the PEM text `text`: one `PRIVATE KEY`, of Ed25519.
    ///
    /// # Errors
    ///
    /// [`KeyError`] if it holds no such key. The error never holds a byte of the text.
    pub fn from_pem(text: &[u8]) -> Result<Self, KeyError> {
        let der = PrivatePkcs8KeyDer::from_pem_slice(text)
            .map_err(|_| KeyError("no private key in PKCS#8 in the text"))?;
        Self::from_pkcs8(Zeroizing::new(der.secret_pkcs8_der().to_vec()))
    }

    /// The key as the PEM text `PRIVATE KEY`, wiped from memory once dropped.
    pub fn to_pem(&self) -> Zeroizing<String> {
        pem::encode(pem::PRIVATE_KEY, &self.pkcs8)
    }

    /// Its public half.
    pub const fn public(&self) -> PublicKey {
        self.public
    }

    /// The key as the certificate generator signs with it.
    pub(crate) fn pair(&self) -> Result<rcgen::KeyPair, KeyError> {
        pair_of(&self.pkcs8)
    }

    /// The key as TLS signs with it.
    pub(crate) fn private_key_der(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.pkcs8.to_vec()))
    }
}

/// The key of the PKCS#8 document `der`, for the certificate generator: of Ed25519 alone.
fn pair_of(der: &[u8]) -> Result<rcgen::KeyPair, KeyError> {
    let document = PrivatePkcs8KeyDer::from(der);
    rcgen::KeyPair::from_pkcs8_der_and_sign_algo(&document, &rcgen::PKCS_ED25519)
        .map_err(|_| KeyError("not a private key of Ed25519 in PKCS#8"))
}

impl fmt::Debug for SecretKey {
    /// Its public half alone.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretKey")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}
