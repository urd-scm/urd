//! A join: how a node with no certificate gets one, with a token.
//!
//! **The node that joins** makes its key itself, where it runs: the key never leaves it.
//! It opens a connection to the authority's node ([`connect`]): TLS 1.3, offering
//! [`JOIN_ALPN`] alone by ALPN, with no certificate of its own. It takes the handshake only
//! if the other end presents the authority's own certificate, the one whose fingerprint
//! the token carries, and signs the handshake with the authority's key
//! (`Pinned`, in [`crate::verify`]): so the token goes to the holder of that key alone, never to
//! another node of the cluster, nor to anyone between. Over that connection it sends the
//! token, its node's number and its public key, and gets a certificate back, with the time
//! it holds, which it checks in full before it keeps it ([`check_issued`]): signed by that
//! authority, holding now, naming its node, of its key, and holding over that time exactly,
//! which the node keeps to know when to renew. A renewal's certificate, which comes over a
//! link, is checked the same way.
//!
//! **The authority's node** tells a join from a link by the greeting's ALPN ([`is_join`]),
//! and serves it with [`server_config`]: its own certificate and key, no certificate asked
//! of the other end. Such a connection serves the join alone: the token checks the node
//! that joins, as [`crate::token`] and [`crate::store::TokenStore`] say.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustls::client::Resumption;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::server::{ClientHello, NoServerSessionStorage};
use rustls::{ClientConfig, ServerConfig};
use tokio_rustls::{TlsConnector, client::TlsStream};
use urd_env::{Env, Net as _, StreamOf};
use webpki::KeyUsage;

use crate::authority::{Authority, Fingerprint, Validity};
use crate::key::PublicKey;
use crate::link::{HANDSHAKE, LinkError, certified, provider};
use crate::node::NodeId;
use crate::peer::Peer;
use crate::verify::{Clock, ED25519_ONLY, Pinned, unix};

/// The protocol a join offers by ALPN.
pub const JOIN_ALPN: &[u8] = b"urd-join/1";

/// The name a join is opened to: it plays no part in the checks, the fingerprint does.
const JOIN_NAME: &str = "authority.urd.invalid";

/// Whether the greeting `hello` is that of a join: whether it offers [`JOIN_ALPN`].
pub fn is_join(hello: &ClientHello<'_>) -> bool {
    hello
        .alpn()
        .is_some_and(|mut offered| offered.any(|protocol| protocol == JOIN_ALPN))
}

/// The configuration of TLS the authority's node serves joins with, at the times of the
/// clock of `env`: TLS 1.3, [`JOIN_ALPN`], the authority's certificate and key, no
/// certificate asked, no resumption.
///
/// # Errors
///
/// [`LinkError::Identity`] if the authority's key can't be used.
pub fn server_config<E: Env>(
    env: E,
    authority: &Authority,
) -> Result<Arc<ServerConfig>, LinkError> {
    let provider = provider();
    let key = certified(&provider, authority.cert(), authority.secret_key())?;
    let mut config = ServerConfig::builder_with_details(provider, Arc::new(Clock(env)))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|error| LinkError::Identity(error.to_string()))?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(rustls::sign::SingleCertAndKey::from(key)));
    config.alpn_protocols = vec![JOIN_ALPN.to_vec()];
    config.session_storage = Arc::new(NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    Ok(Arc::new(config))
}

/// Opens the connection of a join to the node at `host` and `port`, which must present
/// the certificate whose fingerprint is `fingerprint`, as the [module](self) says; and
/// gives that certificate with it.
///
/// # Errors
///
/// [`LinkError`] if the connection fails, the node there is not the authority, or the
/// handshake takes longer than [`HANDSHAKE`].
pub async fn connect<E: Env>(
    env: &E,
    host: &str,
    port: u16,
    fingerprint: Fingerprint,
) -> Result<(TlsStream<StreamOf<E>>, CertificateDer<'static>), LinkError> {
    let mut config = ClientConfig::builder_with_details(provider(), Arc::new(Clock(env.clone())))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|error| LinkError::Identity(error.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned(fingerprint)))
        .with_no_client_auth();
    config.alpn_protocols = vec![JOIN_ALPN.to_vec()];
    config.resumption = Resumption::disabled();
    let opening = async {
        let stream = env.net().connect(host, port).await.map_err(LinkError::Io)?;
        let name = ServerName::try_from(JOIN_NAME)
            .map_err(|error| LinkError::Identity(error.to_string()))?;
        let tls = TlsConnector::from(Arc::new(config))
            .connect(name, stream)
            .await
            .map_err(LinkError::Io)?;
        // The handshake pinned the first certificate: it is the authority's.
        let authority = tls
            .get_ref()
            .1
            .peer_certificates()
            .and_then(<[_]>::first)
            .map(|cert| cert.clone().into_owned())
            .ok_or_else(|| {
                LinkError::Identity("the authority presented no certificate".to_owned())
            })?;
        Ok((tls, authority))
    };
    tokio::time::timeout(HANDSHAKE, opening)
        .await
        .map_err(|_| LinkError::TimedOut)?
}

/// Checks the certificate `cert` the authority gave the node `node` for its key `key`, at a
/// join or a renewal, said to hold over `validity`: signed by the authority of the
/// certificate `authority`, directly; holding now, by the clock of `env`; allowing both
/// sides of a link; naming `node`, strictly; of `key`; and holding over `validity` exactly,
/// which the node keeps to know when to renew: the certificate is checked to hold at both
/// ends of it, and to hold no second before nor after, so that `validity` is the
/// certificate's own without a parser of its dates. Gives what it names.
///
/// # Errors
///
/// [`LinkError::Identity`] at the first check it fails.
pub fn check_issued<E: Env>(
    env: &E,
    authority: &CertificateDer<'_>,
    cert: &CertificateDer<'_>,
    (node, key): (NodeId, &PublicKey),
    validity: Validity,
) -> Result<Peer, LinkError> {
    let wrong =
        |why: String| LinkError::Identity(format!("the certificate the authority gave: {why}"));
    let anchor = webpki::anchor_from_trusted_cert(authority)
        .map_err(|error| wrong(format!("the authority's certificate: {error:?}")))?;
    let parsed =
        webpki::EndEntityCert::try_from(cert).map_err(|error| wrong(format!("{error:?}")))?;
    let holds_at = |at: SystemTime, usage: KeyUsage| {
        let at = unix(at).ok_or_else(|| wrong("a time before 1970".to_owned()))?;
        parsed
            .verify_for_usage(
                ED25519_ONLY.all,
                std::slice::from_ref(&anchor),
                &[],
                at,
                usage,
                None,
                None,
            )
            .map(|_| ())
            .map_err(|error| wrong(format!("{error:?}")))
    };
    for usage in [KeyUsage::client_auth(), KeyUsage::server_auth()] {
        holds_at(env.now(), usage)?;
    }
    let second = Duration::from_secs(1);
    let Validity {
        not_before,
        not_after,
    } = validity;
    let before = not_before.checked_sub(second).unwrap_or(UNIX_EPOCH);
    let bounds_hold = holds_at(not_before, KeyUsage::server_auth()).is_ok()
        && holds_at(not_after, KeyUsage::server_auth()).is_ok()
        && (before == not_before || holds_at(before, KeyUsage::server_auth()).is_err())
        && holds_at(not_after + second, KeyUsage::server_auth()).is_err();
    if !bounds_hold {
        return Err(wrong(
            "it does not hold over the time it was said to".to_owned(),
        ));
    }
    let peer = Peer::from_cert(&parsed).map_err(|error| wrong(error.to_string()))?;
    if peer.node != node {
        return Err(wrong(format!(
            "it names the node {}, not {node}",
            peer.node
        )));
    }
    if parsed.subject_public_key_info().as_ref() != key.subject_public_key_info() {
        return Err(wrong("it is not of this node's key".to_owned()));
    }
    Ok(peer)
}
