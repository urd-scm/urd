//! SSH keys for the tests of signing in: Ed25519 keys made from a seed, which sign as
//! `ssh-keygen -Y sign` signs, in the process, so that a test needs no `ssh-keygen`; and the
//! real `ssh-keygen`, where it is installed, with keys of its own in a scratch directory.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    dead_code,
    reason = "tests"
)]

use std::fmt::Write as _;

use ed25519_dalek::Signer as _;
use sha2::{Digest as _, Sha512};
use urd_auth::ssh::{Key, KeyLine, armor};

/// An Ed25519 key of a test.
pub struct TestKey {
    signing: ed25519_dalek::SigningKey,
    comment: String,
}

impl TestKey {
    /// The key of the seed `seed`, its comment `comment`.
    pub fn new(seed: u8, comment: &str) -> Self {
        Self {
            signing: ed25519_dalek::SigningKey::from_bytes(&[seed; 32]),
            comment: comment.to_owned(),
        }
    }

    /// The blob of its public key.
    pub fn blob(&self) -> Vec<u8> {
        let mut blob = string(b"ssh-ed25519");
        blob.extend(string(self.signing.verifying_key().as_bytes()));
        blob
    }

    /// Its public key.
    pub fn key(&self) -> Key {
        Key::from_blob(&self.blob()).unwrap()
    }

    /// Its line of `authorized_keys`, with its comment.
    pub fn line(&self) -> String {
        KeyLine {
            key: self.key(),
            comment: self.comment.clone(),
        }
        .to_string()
    }

    /// Its fingerprint.
    pub fn fingerprint(&self) -> String {
        self.key().fingerprint()
    }

    /// The armored signature of `message` in `namespace`, of SHA-512, as
    /// `ssh-keygen -Y sign` makes it.
    pub fn sign(&self, namespace: &str, message: &[u8]) -> String {
        let mut signed = b"SSHSIG".to_vec();
        signed.extend(string(namespace.as_bytes()));
        signed.extend(string(b""));
        signed.extend(string(b"sha512"));
        signed.extend(string(&Sha512::digest(message)));
        let signature = self.signing.sign(&signed);
        let mut proof = string(b"ssh-ed25519");
        proof.extend(string(&signature.to_bytes()));
        let mut blob = b"SSHSIG".to_vec();
        blob.extend(1_u32.to_be_bytes());
        blob.extend(string(&self.blob()));
        blob.extend(string(namespace.as_bytes()));
        blob.extend(string(b""));
        blob.extend(string(b"sha512"));
        blob.extend(string(&proof));
        armor(&blob)
    }
}

/// `bytes` as an SSH string: its length in 4 bytes, big-endian, then the bytes.
pub fn string(bytes: &[u8]) -> Vec<u8> {
    let mut out = u32::try_from(bytes.len()).unwrap().to_be_bytes().to_vec();
    out.extend_from_slice(bytes);
    out
}

/// The bytes a sign-in signs, for `address`, `user` and `challenge`.
pub fn login_message(address: &str, user: &str, challenge: &[u8]) -> Vec<u8> {
    let mut text = format!("urd-login v1\n{address}\n{user}\n");
    for byte in challenge {
        let _ = write!(text, "{byte:02x}");
    }
    text.into_bytes()
}
