//! The authority: its key and its certificate, which sign and check every node's.

use std::fmt;
use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyUsagePurpose, SanType, SerialNumber,
};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;
use sha2::{Digest as _, Sha256};
use urd_env::Env;
use zeroize::Zeroizing;

use crate::key::{PublicKey, SecretKey};
use crate::node::{NodeId, Roles};
use crate::peer::{self, Serial};
use crate::pem;

/// How long the authority's certificate lasts: ten years.
pub const AUTHORITY_LIFETIME: Duration = Duration::from_hours(24 * 3653);

/// How long a node's certificate lasts, unless told otherwise: seven days.
pub const NODE_LIFETIME: Duration = Duration::from_hours(24 * 7);

/// How far before its making a certificate starts to hold: five minutes, so that a node
/// whose clock is a little behind the authority's takes it at once.
pub const BACKDATE: Duration = Duration::from_mins(5);

/// The SHA-256 of the authority's certificate, as DER encodes it: what a join token
/// carries, so that the node that joins trusts the authority it names and no other.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint(pub [u8; 32]);

impl Fingerprint {
    /// The fingerprint of the certificate `cert`.
    pub fn of(cert: &[u8]) -> Self {
        Self(Sha256::digest(cert).into())
    }
}

impl fmt::Display for Fingerprint {
    /// `sha256:` and the 64 hexadecimal digits of the hash.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sha256:{}", crate::hex(&self.0))
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({self})")
    }
}

/// When a certificate holds: from `not_before` to `not_after`, both whole seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Validity {
    /// The first second it holds.
    pub not_before: SystemTime,
    /// The last second it holds.
    pub not_after: SystemTime,
}

impl Validity {
    /// From [`BACKDATE`] before `now` to `lifetime` after it, in whole seconds.
    pub fn from_now(now: SystemTime, lifetime: Duration) -> Self {
        let now = whole_seconds(now);
        Self {
            not_before: now.checked_sub(BACKDATE).unwrap_or(UNIX_EPOCH),
            not_after: now + lifetime,
        }
    }

    /// When a certificate of this validity is renewed: two thirds of the way from its
    /// start to its end.
    pub fn renewal(&self) -> SystemTime {
        let life = self
            .not_after
            .duration_since(self.not_before)
            .unwrap_or_default();
        self.not_before + life * 2 / 3
    }
}

/// `at`, its fraction of a second dropped, as a certificate keeps it.
fn whole_seconds(at: SystemTime) -> SystemTime {
    let seconds = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    UNIX_EPOCH + Duration::from_secs(seconds)
}

/// A certificate the authority signed for a node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issued {
    /// The certificate, in DER.
    pub cert: CertificateDer<'static>,
    /// Its serial.
    pub serial: Serial,
    /// When it holds.
    pub validity: Validity,
}

/// Why the authority could not make, read or use a certificate.
#[derive(Debug)]
#[non_exhaustive]
pub enum AuthorityError {
    /// The key does not read, or is not the key of the certificate.
    Key(String),
    /// The certificate does not read, or is not an authority's.
    Certificate(String),
    /// The certificate could not be made.
    Signing(String),
    /// The environment gave no randomness.
    Random(io::Error),
}

impl fmt::Display for AuthorityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Key(why) => write!(f, "the authority's key: {why}"),
            Self::Certificate(why) => write!(f, "the authority's certificate: {why}"),
            Self::Signing(why) => write!(f, "a certificate could not be made: {why}"),
            Self::Random(error) => write!(f, "no randomness for a key or a serial: {error}"),
        }
    }
}

impl std::error::Error for AuthorityError {}

/// The authority of a cluster: its private key and its certificate, signed by itself.
///
/// Its certificate's subject is `CN=urd cluster authority <id>`, where `<id>` is the first
/// 8 bytes of the SHA-256 of its public key, in hexadecimal: made again from the key alone,
/// so that the name of every certificate it signs is that of its own certificate, without
/// reading the certificate back.
pub struct Authority {
    key: SecretKey,
    cert: CertificateDer<'static>,
    fingerprint: Fingerprint,
}

impl fmt::Debug for Authority {
    /// Its fingerprint alone: never its key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Authority")
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

impl Authority {
    /// A new authority: a key drawn from the randomness of `env`, and a certificate of
    /// [`AUTHORITY_LIFETIME`] from now, by its clock, that may sign certificates of nodes
    /// and no other authority's.
    ///
    /// # Errors
    ///
    /// [`AuthorityError`] if `env` has no randomness, or the certificate can't be made.
    pub fn generate<E: Env>(env: &E) -> Result<Self, AuthorityError> {
        let key = SecretKey::generate(env).map_err(AuthorityError::Random)?;
        let mut params = authority_params(&key.public());
        let validity = Validity::from_now(env.now(), AUTHORITY_LIFETIME);
        params.not_before = date(validity.not_before);
        params.not_after = date(validity.not_after);
        params.serial_number = Some(serial(env)?.into());
        let pair = key
            .pair()
            .map_err(|error| AuthorityError::Key(error.to_string()))?;
        let cert = params
            .self_signed(&pair)
            .map_err(|error| AuthorityError::Signing(error.to_string()))?;
        let cert = cert.der().clone();
        Ok(Self {
            fingerprint: Fingerprint::of(&cert),
            key,
            cert,
        })
    }

    /// The authority of the certificate `cert` and the private key `key`, both in PEM.
    ///
    /// # Errors
    ///
    /// [`AuthorityError`] if either does not read, or the key is not the certificate's.
    pub fn from_pem(cert: &[u8], key: &[u8]) -> Result<Self, AuthorityError> {
        let cert = CertificateDer::from_pem_slice(cert)
            .map_err(|_| AuthorityError::Certificate("no certificate in PEM".to_owned()))?;
        let key =
            SecretKey::from_pem(key).map_err(|error| AuthorityError::Key(error.to_string()))?;
        let parsed = webpki::EndEntityCert::try_from(&cert)
            .map_err(|error| AuthorityError::Certificate(format!("{error:?}")))?;
        if parsed.subject_public_key_info().as_ref() != key.public().subject_public_key_info() {
            return Err(AuthorityError::Key(
                "it is not the key of the certificate".to_owned(),
            ));
        }
        webpki::anchor_from_trusted_cert(&cert)
            .map_err(|error| AuthorityError::Certificate(format!("{error:?}")))?;
        Ok(Self {
            fingerprint: Fingerprint::of(&cert),
            key,
            cert,
        })
    }

    /// Its certificate, in DER.
    pub fn cert(&self) -> &CertificateDer<'static> {
        &self.cert
    }

    /// Its certificate, in PEM.
    pub fn cert_pem(&self) -> String {
        pem::encode(pem::CERTIFICATE, &self.cert).to_string()
    }

    /// Its private key, in PEM, wiped from memory once dropped.
    pub fn key_pem(&self) -> Zeroizing<String> {
        self.key.to_pem()
    }

    /// The fingerprint of its certificate.
    pub fn fingerprint(&self) -> Fingerprint {
        self.fingerprint
    }

    /// Its key, as TLS signs with it: a join is served with the authority's own
    /// certificate, so that only its key's holder answers one (see [`crate::join`]).
    pub(crate) fn secret_key(&self) -> &SecretKey {
        &self.key
    }

    /// The certificate of the node `node`, of the roles `roles`, for its public key `key`,
    /// holding within `validity`, with a serial drawn from the randomness of `env`: see the
    /// [crate's documentation](crate) for what it holds.
    ///
    /// # Errors
    ///
    /// [`AuthorityError`] if `roles` is empty, `env` has no randomness, or the certificate
    /// can't be made.
    pub fn issue<E: Env>(
        &self,
        env: &E,
        node: NodeId,
        roles: Roles,
        key: &PublicKey,
        validity: Validity,
    ) -> Result<Issued, AuthorityError> {
        if roles.is_empty() {
            return Err(AuthorityError::Signing(
                "a node's certificate gives one role or more".to_owned(),
            ));
        }
        let serial = serial(env)?;
        let mut params = CertificateParams::default();
        params.not_before = date(validity.not_before);
        params.not_after = date(validity.not_after);
        params.serial_number = Some(serial.clone().into());
        params.distinguished_name = DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, format!("urd node {node}"));
        params.subject_alt_names = peer::names(node, roles)
            .into_iter()
            .map(|uri| {
                uri.try_into()
                    .map(SanType::URI)
                    .map_err(|error: rcgen::Error| AuthorityError::Signing(error.to_string()))
            })
            .collect::<Result<_, _>>()?;
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let pair = self
            .key
            .pair()
            .map_err(|error| AuthorityError::Key(error.to_string()))?;
        let issuer = Issuer::new(authority_params(&self.key.public()), pair);
        let cert = params
            .signed_by(key, &issuer)
            .map_err(|error| AuthorityError::Signing(error.to_string()))?;
        Ok(Issued {
            cert: cert.der().clone(),
            serial,
            validity: Validity {
                not_before: whole_seconds(validity.not_before),
                not_after: whole_seconds(validity.not_after),
            },
        })
    }
}

/// What the authority's certificate says of it but its time and serial, made again from
/// its public key `public` alone: its name, and that it signs certificates of nodes alone.
fn authority_params(public: &PublicKey) -> CertificateParams {
    let id = Sha256::digest(public.to_bytes());
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(
        DnType::CommonName,
        format!("urd cluster authority {}", crate::hex(&id[..8])),
    );
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    params
}

/// A serial drawn from the randomness of `env`: 16 bytes, the first from 1 to 127, so that
/// DER encodes it as it is, a positive number of 16 bytes.
fn serial<E: Env>(env: &E) -> Result<Serial, AuthorityError> {
    let mut bytes = [0; 16];
    env.fill_random(&mut bytes)
        .map_err(AuthorityError::Random)?;
    bytes[0] &= 0x7f;
    if bytes[0] == 0 {
        bytes[0] = 1;
    }
    Ok(Serial::new(&bytes))
}

impl From<Serial> for SerialNumber {
    fn from(serial: Serial) -> Self {
        SerialNumber::from_slice(serial.as_bytes())
    }
}

/// The time `at` as the certificate generator takes it.
/// `at`, for people and logs, to the second, in UTC: `2027-01-08 12:00:00 UTC`.
pub fn utc(at: SystemTime) -> String {
    let at = date(at);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second()
    )
}

fn date(at: SystemTime) -> time::OffsetDateTime {
    let seconds = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let seconds = i64::try_from(seconds).unwrap_or(i64::MAX);
    time::OffsetDateTime::from_unix_timestamp(seconds).unwrap_or(time::OffsetDateTime::UNIX_EPOCH)
}
