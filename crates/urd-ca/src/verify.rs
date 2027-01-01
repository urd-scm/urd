//! The checks of a certificate at each handshake of a link, on both sides.
//!
//! A node checks the certificate of the node at the other end, whether it opened the link
//! or accepted it (`Trust::check`), in this order:
//!
//! 1. it reads as a certificate;
//! 2. the cluster's authority signed it, directly: the one trust anchor is the authority's
//!    certificate, and no certificate between is taken, whatever the peer sends;
//! 3. it holds at this time, by the clock of the environment ([`Env::now`]), never the
//!    system's, so that a simulation decides when certificates expire;
//! 4. its extended key usage allows the side it is on: a client's authentication for the
//!    node that opened the link, a server's for the node that accepted it;
//! 5. it names a node, strictly ([`Peer::from_cert`]);
//! 6. its serial is not revoked, and its node not removed, in the list as it is at this
//!    handshake ([`crate::revoked`]).
//!
//! The signatures are of Ed25519 alone, the certificate's and the handshake's: every key of
//! a cluster is one. A link is TLS 1.3, with no resumption of sessions: each connection
//! checks its certificates again, so that a revoked or expired one is refused at its next
//! connection. A link open already when the list changes is checked again by the server
//! that runs it: at every call, and when the list is read again, when it is closed if its
//! certificate is refused now.

use std::fmt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, TrustAnchor, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::time_provider::TimeProvider;
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error, OtherError, SignatureScheme,
};
use urd_env::Env;
use webpki::KeyUsage;

use crate::authority::Fingerprint;
use crate::peer::{NotANode, Peer};
use crate::revoked::Revocations;

/// The signatures a link checks: Ed25519's, and no other.
pub(crate) static ED25519_ONLY: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: &[webpki::ring::ED25519],
    mapping: &[(SignatureScheme::ED25519, &[webpki::ring::ED25519])],
};

/// The time `at`, as TLS reads it; none before 1970.
pub(crate) fn unix(at: SystemTime) -> Option<UnixTime> {
    at.duration_since(UNIX_EPOCH)
        .ok()
        .map(UnixTime::since_unix_epoch)
}

/// The clock of an environment, as rustls reads the time.
pub(crate) struct Clock<E>(pub(crate) E);

impl<E> fmt::Debug for Clock<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Clock")
    }
}

impl<E: Env> TimeProvider for Clock<E> {
    fn current_time(&self) -> Option<UnixTime> {
        unix(self.0.now())
    }
}

/// What a node trusts and refuses: the authority's certificate, the clock, the list of
/// revoked serials.
pub(crate) struct Trust<E> {
    env: E,
    anchor: TrustAnchor<'static>,
    /// The authority's name, which a node asks the client's certificate to be signed by.
    subjects: Vec<DistinguishedName>,
    revoked: Revocations,
}

impl<E> fmt::Debug for Trust<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Trust")
            .field("revoked", &self.revoked.len())
            .finish_non_exhaustive()
    }
}

/// A certificate refused for a reason rustls has no name for.
#[derive(Debug)]
struct Refused(String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// `why` as a refusal of a certificate.
fn other(why: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::InvalidCertificate(CertificateError::Other(OtherError(Arc::new(why))))
}

impl<E: Env> Trust<E> {
    /// What trusts the authority of the certificate `authority`, and refuses the serials of
    /// `revoked`, at the times of the clock of `env`.
    ///
    /// # Errors
    ///
    /// If the certificate does not read as a trust anchor.
    pub(crate) fn new(
        env: E,
        authority: &CertificateDer<'_>,
        revoked: Revocations,
    ) -> Result<Self, Error> {
        let anchor = webpki::anchor_from_trusted_cert(authority)
            .map_err(pki_error)?
            .to_owned();
        let subjects = vec![DistinguishedName::in_sequence(anchor.subject.as_ref())];
        Ok(Self {
            env,
            anchor,
            subjects,
            revoked,
        })
    }

    /// The node the certificate `end_entity` names, once checked for `usage` as the
    /// [module](self) says.
    ///
    /// # Errors
    ///
    /// The refusal of the first check it fails, as TLS sends it to the peer.
    pub(crate) fn check(
        &self,
        end_entity: &CertificateDer<'_>,
        usage: KeyUsage,
    ) -> Result<Peer, Error> {
        let cert = webpki::EndEntityCert::try_from(end_entity)
            .map_err(|_| Error::InvalidCertificate(CertificateError::BadEncoding))?;
        let now =
            unix(self.env.now()).ok_or_else(|| other(Refused("a clock before 1970".to_owned())))?;
        cert.verify_for_usage(
            ED25519_ONLY.all,
            std::slice::from_ref(&self.anchor),
            &[],
            now,
            usage,
            None,
            None,
        )
        .map_err(pki_error)?;
        let peer = Peer::from_cert(&cert).map_err(|error: NotANode| other(error))?;
        if self.revoked.refuses(&peer) {
            return Err(Error::InvalidCertificate(CertificateError::Revoked));
        }
        Ok(peer)
    }
}

/// The refusal of TLS for the error `error` of a certificate's check.
fn pki_error(error: webpki::Error) -> Error {
    use webpki::Error as E;
    let kind = match error {
        E::BadDer | E::BadDerTime | E::TrailingData(_) => CertificateError::BadEncoding,
        E::CertNotValidYet { .. } => CertificateError::NotValidYet,
        E::CertExpired { .. } | E::InvalidCertValidity => CertificateError::Expired,
        E::UnknownIssuer => CertificateError::UnknownIssuer,
        E::CertRevoked => CertificateError::Revoked,
        E::InvalidSignatureForPublicKey => CertificateError::BadSignature,
        other => {
            return Error::InvalidCertificate(CertificateError::Other(OtherError(Arc::new(
                Refused(format!("{other:?}")),
            ))));
        }
    };
    Error::InvalidCertificate(kind)
}

/// The check of the certificate of the node that opened a link, by the node that accepted
/// it: a certificate is required.
pub(crate) struct ClientCheck<E>(pub(crate) Arc<Trust<E>>);

impl<E> fmt::Debug for ClientCheck<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ClientCheck").field(&self.0).finish()
    }
}

impl<E: Env> ClientCertVerifier for ClientCheck<E> {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &self.0.subjects
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.0
            .check(end_entity, KeyUsage::client_auth())
            .map(|_| ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &ED25519_ONLY)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &ED25519_ONLY)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ED25519_ONLY.supported_schemes()
    }
}

/// The check of the certificate of the node that accepted a link, by the node that opened
/// it. The name the link was opened to plays no part: a node is named by its certificate,
/// and the caller that expects a node compares it with the peer's (see
/// [`crate::link::Links::connect`]).
pub(crate) struct ServerCheck<E>(pub(crate) Arc<Trust<E>>);

impl<E> fmt::Debug for ServerCheck<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ServerCheck").field(&self.0).finish()
    }
}

impl<E: Env> ServerCertVerifier for ServerCheck<E> {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.0
            .check(end_entity, KeyUsage::server_auth())
            .map(|_| ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &ED25519_ONLY)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &ED25519_ONLY)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ED25519_ONLY.supported_schemes()
    }
}

/// The check, by a node that joins, of the node it joins through: that it presents the
/// authority's own certificate, the one whose fingerprint the token carries, and signs the
/// handshake with its key. So only the holder of the authority's key reads the token: not
/// another node of the cluster, not anyone between.
///
/// Nothing else of the certificate is checked, as a pinned key is: not its time, not its
/// name, not a chain. The certificate the node gets back is checked against it in full
/// (see [`crate::join`]).
#[derive(Debug)]
pub(crate) struct Pinned(pub(crate) Fingerprint);

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if Fingerprint::of(end_entity) != self.0 {
            return Err(other(Refused(
                "the node joined through is not the authority the token names: check the \
                 address, or the token"
                    .to_owned(),
            )));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &ED25519_ONLY)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &ED25519_ONLY)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ED25519_ONLY.supported_schemes()
    }
}
