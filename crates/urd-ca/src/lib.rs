//! The cluster's own authority: the certificates of its nodes, the one-time tokens a node
//! joins with, and the links of mutual TLS between nodes.
//!
//! The nodes of a cluster check each other with no setup: the first node makes an
//! authority ([`Authority::generate`]), a key and a certificate of its own; each node
//! that joins gets a certificate from it with a token ([`join`]), and renews it before it
//! expires, over a link; every link is TLS 1.3 with a certificate on both sides, each
//! checked by the other ([`verify`]), and tells each side who the other is ([`Links`]).
//!
//! # A node's certificate
//!
//! Made by the authority ([`Authority::issue`]), for a key the node made itself, of
//! Ed25519:
//!
//! | Field | What it holds |
//! |---|---|
//! | issuer | the authority's name: `CN=urd cluster authority <id>` |
//! | subject | `CN=urd node <node>`, for the eyes of people: nothing reads it |
//! | serial | 16 random bytes, the first from 1 to 127: what revokes it |
//! | validity | from 5 minutes before it was made, for a node whose clock is behind, to 7 days after it, unless told otherwise; in whole seconds |
//! | subject's alternative names | URIs alone, below |
//! | basic constraints | not an authority |
//! | key usage | digital signature |
//! | extended key usage | a server's and a client's authentication: a node opens links and accepts them |
//!
//! Its names are URIs, and nothing else, neither a DNS name nor an address:
//!
//! - `urd://node/<node>`, exactly one: the node's number, 16 hexadecimal digits in lower
//!   case, as `0123456789abcdef`;
//! - `urd://role/<role>`, one or more, each once: a role the node may take, of `api`,
//!   `store`, `meta`, `cache` and `derive`.
//!
//! A certificate with another name, a role it does not know, no role, or two nodes names no
//! node ([`Peer::from_cert`]): a reader refuses what it does not know, and a new role comes
//! with a new version of every node.
//!
//! The authority's own certificate is signed by itself, for 10 years: `CN=urd cluster
//! authority <id>`, `<id>` the first 8 bytes of the SHA-256 of its public key in
//! hexadecimal; an authority that signs certificates of nodes and of no other authority
//! (a path of length 0); key usages: signing certificates and lists of revocations, and
//! digital signature, with which it also signs the handshakes of the joins it serves.
//! Its [`Fingerprint`] is the SHA-256 of it, as DER encodes it.
//!
//! # A join token
//!
//! See [`token`] for its format and its checks, and [`tokens`] for its single use.
//!
//! # The checks of a link
//!
//! See [`verify`] for the checks of each handshake, and [`join`] for the check of the
//! authority by a node that joins, and of the certificate it gets.
//!
//! # What this crate does not read
//!
//! No X.509 parser is written here: a certificate is made by `rcgen`, and read by
//! `rustls-webpki` alone, which checks its chain, its time and its usages, and gives its
//! URIs, its serial and its public key. Its dates, which webpki does not give, are kept
//! beside it where they are needed: in the node's file, and in the answers of a join and
//! of a renewal, checked against the certificate with webpki at both ends
//! ([`join::check_issued`]).
//!
//! # Keys
//!
//! See [`key`]: drawn from the environment's randomness, never shown, wiped from memory
//! once dropped. Their files are private ([`store`]).
//!
//! # Time
//!
//! Every check of time reads the clock of the environment ([`urd_env::Env::now`]), never
//! the system's: a simulation decides when tokens and certificates expire.

pub mod authority;
pub mod issued;
pub mod join;
pub mod key;
pub mod link;
pub mod node;
pub mod peer;
mod pem;
pub mod revoked;
pub mod store;
pub mod token;
pub mod tokens;
pub mod verify;

pub use authority::{
    AUTHORITY_LIFETIME, Authority, AuthorityError, Fingerprint, Issued, NODE_LIFETIME, Validity,
    utc,
};
pub use key::{KeyError, PublicKey, SecretKey};
pub use link::{Identity, Link, LinkError, Links};
pub use node::{InvalidName, NodeId, Role, Roles};
pub use peer::{NotANode, Peer, Serial};
pub use revoked::{Revocations, Revoked};
pub use store::{Files, NodeFile, StoreError};
pub use token::{InvalidToken, JoinToken, Refusal, TokenId};

/// `bytes` in hexadecimal, in lower case.
pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 0xf)]));
    }
    text
}
