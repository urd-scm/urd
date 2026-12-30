//! SSH public keys and signatures, read strictly and checked: what a sign-in with an SSH key
//! verifies.
//!
//! # What is read
//!
//! - **A public key**, as a line of `authorized_keys` or a `.pub` file writes it: its type,
//!   the base64 of its blob, and a comment ([`KeyLine`]); or its blob alone
//!   ([`Key::from_blob`]). A line with options before the key is not read.
//! - **A signature** that `ssh-keygen -Y sign` makes (OpenSSH's `sshsig`): armored between
//!   `-----BEGIN SSH SIGNATURE-----` and `-----END SSH SIGNATURE-----`
//!   ([`Signature::from_armored`]), or its blob ([`Signature::from_blob`]). Its envelope
//!   names the key that signed, a namespace, which says what the signature is for, and the
//!   hash of the message signed, `sha512` or `sha256`.
//!
//! # The types of keys
//!
//! A list, [`KeyType::ALL`]: `ssh-ed25519`, `ecdsa-sha2-nistp256`, and the keys of hardware
//! security keys of both, `sk-ssh-ed25519@openssh.com` and
//! `sk-ecdsa-sha2-nistp256@openssh.com`. Any other type is refused with `unsupported-key`
//! ([`SshError::UnsupportedKey`]), whose message names those accepted: RSA and DSA, ECDSA on
//! other curves, and the types to come until they are added to the list.
//!
//! # Strict
//!
//! A value has one encoding, and a key or a signature one blob:
//!
//! - every length is checked against what is left, and the whole against a bound
//!   ([`MAX_SIGNATURE_BYTES`], [`MAX_ARMORED_BYTES`]); no byte may be left over, in the
//!   envelope, the key, the signature, or the numbers of an ECDSA signature;
//! - base64 is the standard alphabet with its padding, its unused bits zero; the armor's
//!   lines are of at most 76 letters, between its two lines, with one line end after the
//!   last or none, and nothing before the first;
//! - the numbers `r` and `s` of an ECDSA signature are positive and written as OpenSSH writes
//!   them, with no leading zero byte but before a first byte whose high bit is set; a point
//!   of P-256 is uncompressed, and on the curve;
//! - the envelope's version is 1, its reserved field empty, its namespace 1 to 255 visible
//!   ASCII letters, and the signature's type is the key's.
//!
//! # No cryptography here
//!
//! This module reads the formats and builds the bytes a key signs. Ed25519 is checked by
//! `ed25519-dalek`, strictly ([`verify_strict`](ed25519_dalek::VerifyingKey::verify_strict),
//! which refuses the signatures that a key of small order or a second form of a signature
//! would pass); ECDSA on P-256 by `p256`; the hashes are `sha2`'s.
//!
//! # What a key signs
//!
//! For a signature of `ssh-keygen -Y sign` (OpenSSH's `PROTOCOL.sshsig`), with `string` the
//! bytes after their length in four bytes:
//!
//! ```text
//! "SSHSIG" ‖ string(namespace) ‖ string("") ‖ string(hash's name) ‖ string(hash(message))
//! ```
//!
//! Ed25519 signs those bytes, ECDSA their SHA-256. A hardware key signs instead (OpenSSH's
//! `PROTOCOL.u2f`)
//!
//! ```text
//! SHA-256(application) ‖ flags ‖ counter ‖ SHA-256(those bytes)
//! ```
//!
//! with the flags and the counter it gives beside its signature, and its signature counts
//! only if its flags say that the user was present ([`SshError::NoUserPresence`]).

use std::fmt;
use std::str::FromStr;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use p256::ecdsa::signature::Verifier as _;
use sha2::{Digest as _, Sha256, Sha512};

/// The first bytes of a signature's blob.
const MAGIC: &[u8; 6] = b"SSHSIG";

/// The version of the envelope read.
const VERSION: u32 = 1;

/// The first line of an armored signature.
const BEGIN: &str = "-----BEGIN SSH SIGNATURE-----";

/// The last line of an armored signature.
const END: &str = "-----END SSH SIGNATURE-----";

/// The letters of base64 per line, as `ssh-keygen` armors a signature.
const LINE: usize = 70;

/// The most letters of base64 a line of an armored signature holds.
const MAX_LINE: usize = 76;

/// The most bytes of a signature's blob: one of the keys accepted takes a few hundred.
pub const MAX_SIGNATURE_BYTES: usize = 8 << 10;

/// The most bytes of an armored signature, or of a line of a public key.
pub const MAX_ARMORED_BYTES: usize = 16 << 10;

/// The most bytes of a namespace.
const MAX_NAMESPACE: usize = 255;

/// The most bytes of the application of a hardware key.
const MAX_APPLICATION: usize = 1024;

/// The most bytes of the comment of a public key's line.
const MAX_COMMENT: usize = 1024;

/// The most bytes of a name from a key or a signature shown in an error.
const MAX_SHOWN: usize = 64;

/// The flag of a hardware key's signature that says the user was present: they touched it.
const USER_PRESENT: u8 = 0x01;

/// The bytes of an Ed25519 public key, and of its signature.
const ED25519_KEY: usize = 32;
const ED25519_SIGNATURE: usize = 64;

/// The bytes of an uncompressed point of P-256: `0x04`, then `x` and `y`.
const P256_POINT: usize = 65;

/// The bytes of a number of P-256.
const P256_NUMBER: usize = 32;

/// The types of keys accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyType {
    /// `ssh-ed25519`.
    Ed25519,
    /// `ecdsa-sha2-nistp256`: ECDSA on P-256.
    EcdsaP256,
    /// `sk-ssh-ed25519@openssh.com`: Ed25519 on a hardware security key.
    SkEd25519,
    /// `sk-ecdsa-sha2-nistp256@openssh.com`: ECDSA on P-256 on a hardware security key.
    SkEcdsaP256,
}

impl KeyType {
    /// Every type accepted, in the order the messages give them.
    pub const ALL: [Self; 4] = [
        Self::Ed25519,
        Self::EcdsaP256,
        Self::SkEd25519,
        Self::SkEcdsaP256,
    ];

    /// Its name, as OpenSSH writes it in a key and before a key's base64.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ed25519 => "ssh-ed25519",
            Self::EcdsaP256 => "ecdsa-sha2-nistp256",
            Self::SkEd25519 => "sk-ssh-ed25519@openssh.com",
            Self::SkEcdsaP256 => "sk-ecdsa-sha2-nistp256@openssh.com",
        }
    }

    /// Whether it is the type of a hardware security key, which signs only when touched.
    pub const fn is_hardware(self) -> bool {
        matches!(self, Self::SkEd25519 | Self::SkEcdsaP256)
    }

    /// The type named `name`, if it is accepted.
    fn from_name(name: &[u8]) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.name().as_bytes() == name)
    }
}

impl fmt::Display for KeyType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The hash of the message a signature signs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HashAlgorithm {
    /// `sha256`.
    Sha256,
    /// `sha512`, which `ssh-keygen` uses unless told otherwise.
    Sha512,
}

impl HashAlgorithm {
    /// Its name in a signature.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Sha512 => "sha512",
        }
    }

    /// The hash named `name`.
    fn from_name(name: &[u8]) -> Result<Self, SshError> {
        match name {
            b"sha256" => Ok(Self::Sha256),
            b"sha512" => Ok(Self::Sha512),
            other => Err(SshError::UnsupportedHash(shown(other))),
        }
    }

    /// The hash of `message`.
    fn digest(self, message: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha256 => Sha256::digest(message).to_vec(),
            Self::Sha512 => Sha512::digest(message).to_vec(),
        }
    }
}

/// What checks a key's signatures.
#[derive(Clone)]
enum Checker {
    Ed25519(ed25519_dalek::VerifyingKey),
    P256(p256::ecdsa::VerifyingKey),
}

/// An SSH public key, of a type accepted.
///
/// Two keys are equal when their blobs are: a key has one blob.
#[derive(Clone)]
pub struct Key {
    kind: KeyType,
    blob: Vec<u8>,
    checker: Checker,
    /// The application of a hardware key: what it signs for, as `ssh:`.
    application: Option<Vec<u8>>,
}

impl Key {
    /// The key whose blob is `blob`: its type's name, then what its type holds.
    ///
    /// # Errors
    ///
    /// [`SshError::UnsupportedKey`] for a type not accepted; [`SshError::Malformed`] if the
    /// blob does not read, holds bytes past the key, or a point that is not one.
    pub fn from_blob(blob: &[u8]) -> Result<Self, SshError> {
        if blob.len() > MAX_SIGNATURE_BYTES {
            return Err(malformed(format!(
                "the key has {} bytes, more than any key accepted",
                blob.len()
            )));
        }
        let mut reader = Reader::new(blob, "the key");
        let name = reader.string()?;
        let kind = KeyType::from_name(name).ok_or_else(|| unsupported(name))?;
        let checker = match kind {
            KeyType::Ed25519 | KeyType::SkEd25519 => ed25519_key(reader.string()?)?,
            KeyType::EcdsaP256 | KeyType::SkEcdsaP256 => {
                if reader.string()? != b"nistp256" {
                    return Err(malformed("the curve of the ECDSA key is not nistp256"));
                }
                p256_key(reader.string()?)?
            }
        };
        let application = if kind.is_hardware() {
            Some(application(reader.string()?)?)
        } else {
            None
        };
        reader.end()?;
        Ok(Self {
            kind,
            blob: blob.to_vec(),
            checker,
            application,
        })
    }

    /// Its blob, as the base64 of its line writes it.
    pub fn blob(&self) -> &[u8] {
        &self.blob
    }

    /// Its type.
    pub fn key_type(&self) -> KeyType {
        self.kind
    }

    /// Its fingerprint, as `ssh-keygen -l` prints it: `SHA256:` and the base64, without
    /// padding, of the SHA-256 of its blob.
    pub fn fingerprint(&self) -> String {
        format!(
            "SHA256:{}",
            STANDARD_NO_PAD.encode(Sha256::digest(&self.blob))
        )
    }

    /// The application a hardware key signs for, such as `ssh:`; `None` for another key.
    pub fn application(&self) -> Option<&[u8]> {
        self.application.as_deref()
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.blob == other.blob
    }
}

impl Eq for Key {}

impl std::hash::Hash for Key {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.blob.hash(state);
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Key")
            .field("type", &self.kind.name())
            .field("fingerprint", &self.fingerprint())
            .finish_non_exhaustive()
    }
}

impl fmt::Display for Key {
    /// Its type's name, a space, and the base64 of its blob: a line of `authorized_keys`
    /// without a comment.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.kind.name(), STANDARD.encode(&self.blob))
    }
}

impl FromStr for Key {
    type Err = SshError;

    /// The key of the line `text`, its comment left out: see [`KeyLine`].
    fn from_str(text: &str) -> Result<Self, SshError> {
        text.parse::<KeyLine>().map(|line| line.key)
    }
}

/// A line of a public key, as a `.pub` file or `authorized_keys` writes it: the type's
/// name, the base64 of the key's blob, and a comment, apart by spaces or tabs. A line end
/// after it is read; options before it are not.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct KeyLine {
    /// The key.
    pub key: Key,
    /// The comment, such as `ada@laptop`; empty if there is none. It holds no control
    /// character, and no space at either end.
    pub comment: String,
}

impl fmt::Display for KeyLine {
    /// The key, then its comment after a space if it has one.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.comment.is_empty() {
            write!(f, "{}", self.key)
        } else {
            write!(f, "{} {}", self.key, self.comment)
        }
    }
}

impl FromStr for KeyLine {
    type Err = SshError;

    /// # Errors
    ///
    /// [`SshError::UnsupportedKey`] for a key of a type not accepted;
    /// [`SshError::Malformed`] for a line that is not one of a key, whose base64 does not
    /// read, whose type is not its key's, or whose comment holds a control character.
    fn from_str(text: &str) -> Result<Self, SshError> {
        if text.len() > MAX_ARMORED_BYTES {
            return Err(malformed("the line of the key is too long"));
        }
        let text = text.strip_suffix('\n').unwrap_or(text);
        let blanks = [' ', '\t'];
        let (kind, rest) = text
            .split_once(blanks)
            .ok_or_else(|| malformed("the line holds no key after its type"))?;
        let rest = rest.trim_start_matches(blanks);
        let (encoded, comment) = match rest.split_once(blanks) {
            Some((encoded, comment)) => (encoded, comment.trim_matches(blanks)),
            None => (rest, ""),
        };
        if comment.len() > MAX_COMMENT || comment.chars().any(char::is_control) {
            return Err(malformed(
                "the comment of the key is too long, or holds a control character",
            ));
        }
        let blob = STANDARD
            .decode(encoded)
            .map_err(|_| malformed("the base64 of the key does not read"))?;
        let key = Key::from_blob(&blob)?;
        if key.kind.name() != kind {
            return Err(malformed(format!(
                "the line says {}, and its key is of {}",
                shown(kind.as_bytes()),
                key.kind.name()
            )));
        }
        Ok(Self {
            key,
            comment: comment.to_owned(),
        })
    }
}

/// The signature itself, as its key's type writes it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Proof {
    Ed25519(ed25519_dalek::Signature),
    P256(p256::ecdsa::Signature),
}

/// What a hardware key gives beside its signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hardware {
    flags: u8,
    counter: u32,
}

/// A signature of `ssh-keygen -Y sign`, read: the key that signed, the namespace, the hash,
/// and the signature. Read is not checked: [`Signature::verify`] checks it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    key: Key,
    namespace: String,
    hash: HashAlgorithm,
    proof: Proof,
    hardware: Option<Hardware>,
}

impl Signature {
    /// The signature that the armored text `text` holds, as `ssh-keygen` writes it.
    ///
    /// # Errors
    ///
    /// The errors of [`dearmor`] and of [`Signature::from_blob`].
    pub fn from_armored(text: &str) -> Result<Self, SshError> {
        Self::from_blob(&dearmor(text)?)
    }

    /// The signature whose blob is `blob`.
    ///
    /// # Errors
    ///
    /// [`SshError::UnsupportedKey`] for a key, or a signature, of a type not accepted;
    /// [`SshError::UnsupportedHash`] for a hash but `sha512` and `sha256`;
    /// [`SshError::Malformed`] for anything else that does not read, as the [module
    /// documentation](self) says.
    pub fn from_blob(blob: &[u8]) -> Result<Self, SshError> {
        if blob.len() > MAX_SIGNATURE_BYTES {
            return Err(malformed(format!(
                "the signature has {} bytes, more than any signature accepted",
                blob.len()
            )));
        }
        let mut reader = Reader::new(blob, "the signature");
        if reader.take(MAGIC.len())? != MAGIC {
            return Err(malformed("the signature does not start with SSHSIG"));
        }
        let version = reader.u32()?;
        if version != VERSION {
            return Err(malformed(format!(
                "the signature is of version {version}, where {VERSION} is read"
            )));
        }
        let key = reader.string()?;
        let namespace = reader.string()?;
        let reserved = reader.string()?;
        let hash = reader.string()?;
        let signature = reader.string()?;
        reader.end()?;
        let key = Key::from_blob(key)?;
        let namespace = namespace_of(namespace)?;
        if !reserved.is_empty() {
            return Err(malformed(
                "the reserved field of the signature is not empty",
            ));
        }
        let hash = HashAlgorithm::from_name(hash)?;
        let (proof, hardware) = proof_of(signature, &key)?;
        Ok(Self {
            key,
            namespace,
            hash,
            proof,
            hardware,
        })
    }

    /// The key that made it.
    pub fn key(&self) -> &Key {
        &self.key
    }

    /// The namespace it was made in: what it is for.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// The hash of the message it signs.
    pub fn hash(&self) -> HashAlgorithm {
        self.hash
    }

    /// Checks that it is a signature of `message`, in `namespace`, by its key; for a
    /// hardware key, made in the user's presence.
    ///
    /// # Errors
    ///
    /// [`SshError::WrongNamespace`] if it was made in another namespace;
    /// [`SshError::BadSignature`] if it does not verify; [`SshError::NoUserPresence`] if a
    /// hardware key made it without its user's touch.
    pub fn verify(&self, namespace: &str, message: &[u8]) -> Result<(), SshError> {
        if self.namespace != namespace {
            return Err(SshError::WrongNamespace {
                found: self.namespace.clone(),
                expected: namespace.to_owned(),
            });
        }
        let mut signed = MAGIC.to_vec();
        put_string(&mut signed, namespace.as_bytes());
        put_string(&mut signed, b"");
        put_string(&mut signed, self.hash.name().as_bytes());
        put_string(&mut signed, &self.hash.digest(message));
        if let Some(hardware) = self.hardware {
            let application = self.key.application.as_deref().unwrap_or_default();
            let mut by_hardware = Sha256::digest(application).to_vec();
            by_hardware.push(hardware.flags);
            by_hardware.extend_from_slice(&hardware.counter.to_be_bytes());
            by_hardware.extend_from_slice(&Sha256::digest(&signed));
            signed = by_hardware;
        }
        let verified = match (&self.key.checker, &self.proof) {
            (Checker::Ed25519(key), Proof::Ed25519(signature)) => {
                key.verify_strict(&signed, signature).is_ok()
            }
            (Checker::P256(key), Proof::P256(signature)) => key.verify(&signed, signature).is_ok(),
            // The signature was read for its key's type: never apart.
            _ => false,
        };
        if !verified {
            return Err(SshError::BadSignature);
        }
        if self
            .hardware
            .is_some_and(|hardware| hardware.flags & USER_PRESENT == 0)
        {
            return Err(SshError::NoUserPresence);
        }
        Ok(())
    }
}

/// The blob of the armored signature `text`.
///
/// # Errors
///
/// [`SshError::Malformed`] if it is larger than [`MAX_ARMORED_BYTES`], if something comes
/// before its first line or after its last line and a line end, if a line is empty or
/// longer than 76 letters, or if its base64 does not read.
pub fn dearmor(text: &str) -> Result<Vec<u8>, SshError> {
    if text.len() > MAX_ARMORED_BYTES {
        return Err(malformed("the armored signature is too long"));
    }
    let body = text
        .strip_prefix(BEGIN)
        .and_then(|rest| rest.strip_prefix('\n'))
        .ok_or_else(|| malformed(format!("the signature does not start with {BEGIN}")))?;
    let body = body.strip_suffix('\n').unwrap_or(body);
    let body = body
        .strip_suffix(END)
        .and_then(|rest| rest.strip_suffix('\n'))
        .ok_or_else(|| malformed(format!("the signature does not end with {END}")))?;
    let mut encoded = String::with_capacity(body.len());
    for line in body.split('\n') {
        if line.is_empty() || line.len() > MAX_LINE {
            return Err(malformed(format!(
                "a line of the armored signature is empty or longer than {MAX_LINE} letters"
            )));
        }
        encoded.push_str(line);
    }
    STANDARD
        .decode(encoded)
        .map_err(|_| malformed("the base64 of the armored signature does not read"))
}

/// `blob` armored as `ssh-keygen` armors a signature: its first line, the base64 in lines of
/// 70 letters, its last line, each ended by a line end.
pub fn armor(blob: &[u8]) -> String {
    let encoded = STANDARD.encode(blob);
    let mut text = String::with_capacity(encoded.len() + encoded.len() / LINE + 64);
    text.push_str(BEGIN);
    text.push('\n');
    let mut rest = encoded.as_str();
    while !rest.is_empty() {
        let (line, after) = rest.split_at(rest.len().min(LINE));
        text.push_str(line);
        text.push('\n');
        rest = after;
    }
    text.push_str(END);
    text.push('\n');
    text
}

/// Why a key or a signature was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SshError {
    /// It does not read: what is wrong.
    Malformed(String),
    /// A key, or a signature, of a type not accepted: its name.
    UnsupportedKey(String),
    /// A hash of the message but `sha512` and `sha256`: its name.
    UnsupportedHash(String),
    /// A signature made in another namespace: for something else.
    WrongNamespace {
        /// Its namespace.
        found: String,
        /// The one asked for.
        expected: String,
    },
    /// The signature does not verify: of other bytes, or by another key.
    BadSignature,
    /// A hardware key signed without its user's touch.
    NoUserPresence,
}

impl SshError {
    /// Its code, for a program: `malformed`, `unsupported-key`, `unsupported-hash`,
    /// `wrong-namespace`, `bad-signature` or `no-user-presence`.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Malformed(_) => "malformed",
            Self::UnsupportedKey(_) => "unsupported-key",
            Self::UnsupportedHash(_) => "unsupported-hash",
            Self::WrongNamespace { .. } => "wrong-namespace",
            Self::BadSignature => "bad-signature",
            Self::NoUserPresence => "no-user-presence",
        }
    }
}

impl fmt::Display for SshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(why) => f.write_str(why),
            Self::UnsupportedKey(found) => {
                write!(
                    f,
                    "keys of type {found} are not accepted: the types accepted are "
                )?;
                for (n, kind) in KeyType::ALL.iter().enumerate() {
                    let before = match n {
                        0 => "",
                        n if n + 1 == KeyType::ALL.len() => " and ",
                        _ => ", ",
                    };
                    write!(f, "{before}{}", kind.name())?;
                }
                f.write_str(" (`ssh-keygen -t ed25519` makes a key of the first)")
            }
            Self::UnsupportedHash(found) => write!(
                f,
                "the signature hashes its message with {found:?}: sha512 or sha256 are accepted"
            ),
            Self::WrongNamespace { found, expected } => write!(
                f,
                "the signature was made for {found:?}, not for {expected:?}: \
                 `ssh-keygen -Y sign -n {expected}` makes one"
            ),
            Self::BadSignature => f.write_str("the signature does not verify"),
            Self::NoUserPresence => f.write_str(
                "the security key signed without its user's presence: touch it when it blinks",
            ),
        }
    }
}

impl std::error::Error for SshError {}

/// The error of what does not read, for `why`.
fn malformed(why: impl Into<String>) -> SshError {
    SshError::Malformed(why.into())
}

/// The refusal of a type named `name`: unsupported if its name is one, else malformed.
fn unsupported(name: &[u8]) -> SshError {
    if name.is_empty() || !name.iter().all(u8::is_ascii_graphic) {
        return malformed("the type of the key is not a name");
    }
    SshError::UnsupportedKey(shown(name))
}

/// `bytes` as text for a message: at most [`MAX_SHOWN`] of them, what is not printable
/// escaped, so that a name from a key never writes a line of a log.
fn shown(bytes: &[u8]) -> String {
    let cut = &bytes[..bytes.len().min(MAX_SHOWN)];
    let text: String = String::from_utf8_lossy(cut).escape_debug().collect();
    if cut.len() < bytes.len() {
        format!("{text}…")
    } else {
        text
    }
}

/// Appends `bytes` to `out` as an SSH string: their length in four bytes, then them.
fn put_string(out: &mut Vec<u8>, bytes: &[u8]) {
    // The bytes put are a namespace, a hash's name and a hash: far below 4 GiB.
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
}

/// The checker of the Ed25519 public key `bytes`.
fn ed25519_key(bytes: &[u8]) -> Result<Checker, SshError> {
    let bytes: &[u8; ED25519_KEY] = bytes
        .try_into()
        .map_err(|_| malformed("an Ed25519 key is not of 32 bytes"))?;
    ed25519_dalek::VerifyingKey::from_bytes(bytes)
        .map(Checker::Ed25519)
        .map_err(|_| malformed("the Ed25519 key is not a point of its curve"))
}

/// The checker of the P-256 public key `point`, uncompressed.
fn p256_key(point: &[u8]) -> Result<Checker, SshError> {
    if point.len() != P256_POINT || point.first() != Some(&4) {
        return Err(malformed(
            "the point of the ECDSA key is not of 65 bytes, uncompressed",
        ));
    }
    p256::ecdsa::VerifyingKey::from_sec1_bytes(point)
        .map(Checker::P256)
        .map_err(|_| malformed("the point of the ECDSA key is not on its curve"))
}

/// The application of a hardware key, `bytes`.
fn application(bytes: &[u8]) -> Result<Vec<u8>, SshError> {
    if bytes.is_empty() || bytes.len() > MAX_APPLICATION || bytes.contains(&0) {
        return Err(malformed(
            "the application of the hardware key is empty, too long, or holds a NUL",
        ));
    }
    Ok(bytes.to_vec())
}

/// The namespace `bytes`: 1 to 255 visible ASCII letters.
fn namespace_of(bytes: &[u8]) -> Result<String, SshError> {
    if bytes.is_empty() || bytes.len() > MAX_NAMESPACE || !bytes.iter().all(u8::is_ascii_graphic) {
        return Err(malformed(
            "the namespace of the signature is not 1 to 255 visible ASCII letters",
        ));
    }
    Ok(bytes.iter().map(|&b| char::from(b)).collect())
}

/// The signature blob `blob`, of `key`'s type, and what a hardware key gives beside it.
fn proof_of(blob: &[u8], key: &Key) -> Result<(Proof, Option<Hardware>), SshError> {
    let mut reader = Reader::new(blob, "the signature of the key");
    let name = reader.string()?;
    if name != key.kind.name().as_bytes() {
        return Err(match KeyType::from_name(name) {
            Some(other) => malformed(format!(
                "a signature of {other} by a key of {}",
                key.kind.name()
            )),
            None => unsupported(name),
        });
    }
    let proof = match key.kind {
        KeyType::Ed25519 | KeyType::SkEd25519 => {
            let bytes: &[u8; ED25519_SIGNATURE] = reader
                .string()?
                .try_into()
                .map_err(|_| malformed("an Ed25519 signature is not of 64 bytes"))?;
            Proof::Ed25519(ed25519_dalek::Signature::from_bytes(bytes))
        }
        KeyType::EcdsaP256 | KeyType::SkEcdsaP256 => {
            let mut numbers = Reader::new(reader.string()?, "the numbers of the ECDSA signature");
            let r = number(numbers.string()?)?;
            let s = number(numbers.string()?)?;
            numbers.end()?;
            let signature = p256::ecdsa::Signature::from_scalars(r, s)
                .map_err(|_| malformed("a number of the ECDSA signature is past its curve's"))?;
            Proof::P256(signature)
        }
    };
    let hardware = if key.kind.is_hardware() {
        Some(Hardware {
            flags: reader.u8()?,
            counter: reader.u32()?,
        })
    } else {
        None
    };
    reader.end()?;
    Ok((proof, hardware))
}

/// The number of an ECDSA signature that the SSH `mpint` `bytes` writes, in 32 bytes: it
/// must be positive, and written as OpenSSH writes it.
fn number(bytes: &[u8]) -> Result<[u8; P256_NUMBER], SshError> {
    let body = match bytes {
        [] => return Err(malformed("a number of the ECDSA signature is zero")),
        [0, rest @ ..] => {
            if rest.first().is_none_or(|first| first & 0x80 == 0) {
                return Err(malformed(
                    "a number of the ECDSA signature has a leading zero byte too many",
                ));
            }
            rest
        }
        [first, ..] if first & 0x80 != 0 => {
            return Err(malformed("a number of the ECDSA signature is negative"));
        }
        all => all,
    };
    if body.len() > P256_NUMBER {
        return Err(malformed(
            "a number of the ECDSA signature is longer than its curve's",
        ));
    }
    let mut out = [0; P256_NUMBER];
    out[P256_NUMBER - body.len()..].copy_from_slice(body);
    Ok(out)
}

/// A reader of the SSH wire format, over `bytes`: each read checks what is left.
struct Reader<'a> {
    bytes: &'a [u8],
    /// What it reads, for its errors.
    what: &'static str,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8], what: &'static str) -> Self {
        Self { bytes, what }
    }

    /// The next `n` bytes.
    fn take(&mut self, n: usize) -> Result<&'a [u8], SshError> {
        if n > self.bytes.len() {
            return Err(malformed(format!(
                "{} ends early: {n} bytes are needed, {} are left",
                self.what,
                self.bytes.len()
            )));
        }
        let (taken, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Ok(taken)
    }

    /// The next byte.
    fn u8(&mut self) -> Result<u8, SshError> {
        Ok(self.take(1)?[0])
    }

    /// The next number of four bytes, the most significant first.
    fn u32(&mut self) -> Result<u32, SshError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| malformed("four bytes are not four"))?;
        Ok(u32::from_be_bytes(bytes))
    }

    /// The next string: its length in four bytes, then its bytes.
    fn string(&mut self) -> Result<&'a [u8], SshError> {
        let len = usize::try_from(self.u32()?).unwrap_or(usize::MAX);
        self.take(len)
    }

    /// Checks that nothing is left.
    fn end(self) -> Result<(), SshError> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(malformed(format!(
                "{} holds {} bytes past its end",
                self.what,
                self.bytes.len()
            )))
        }
    }
}
