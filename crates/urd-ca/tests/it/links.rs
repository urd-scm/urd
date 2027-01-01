//! Links: both sides checked, each refusal of the checks, a new certificate presented.

use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, SignatureScheme};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use urd_ca::{Authority, Identity, Link, LinkError, Links, Revocations, Revoked, Roles, Validity};
use urd_env::{Env, Listener as _, Net as _, RealEnv, StreamOf};

use crate::{Clocked, identity, identity_with, node, run};

fn roles(text: &str) -> Roles {
    text.parse().unwrap()
}

/// The links of `identity`, trusting `authority`, refusing `revoked`.
fn links<E: Env>(
    env: &E,
    authority: &Authority,
    identity: Identity,
    revoked: &Revocations,
) -> Links<E> {
    Links::new(env.clone(), authority.cert(), identity, revoked.clone()).unwrap()
}

/// Accepts one link with `links` on a port of the loopback; gives the port and what the
/// acceptance gives.
async fn accept_one<E: Env>(
    links: Links<E>,
) -> (
    u16,
    tokio::task::JoinHandle<Result<Link<StreamOf<RealEnv>>, LinkError>>,
) {
    let listener = RealEnv::new().net().bind(0).await.unwrap();
    let port = listener.local_port().unwrap();
    let accepting = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        links.accept(stream).await
    });
    (port, accepting)
}

/// The refusal of TLS that `error` holds, if it is one.
fn tls_error(error: &LinkError) -> Option<rustls::Error> {
    match error {
        LinkError::Io(io) => io
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<rustls::Error>())
            .cloned(),
        _ => None,
    }
}

#[test]
fn both_sides_of_a_link_learn_who_the_other_is() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let revoked = Revocations::default();
    let a = links(
        &env,
        &authority,
        identity(&env, &authority, 1, roles("meta")),
        &revoked,
    );
    let b = links(
        &env,
        &authority,
        identity(&env, &authority, 2, roles("store")),
        &revoked,
    );
    run(async {
        let (port, accepting) = accept_one(a).await;
        let mut opened = b.connect("127.0.0.1", port, Some(node(1))).await.unwrap();
        let mut accepted = accepting.await.unwrap().unwrap();
        assert_eq!(opened.peer().node, node(1));
        assert_eq!(opened.peer().roles, roles("meta"));
        assert_eq!(accepted.peer().node, node(2));
        assert_eq!(accepted.peer().roles, roles("store"));
        opened.write_all(b"ping").await.unwrap();
        opened.flush().await.unwrap();
        let mut got = [0; 4];
        accepted.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ping");
        accepted.write_all(b"pong").await.unwrap();
        accepted.flush().await.unwrap();
        opened.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"pong");
    });
}

/// A check of no certificate at all, for a client that presents none.
#[derive(Debug)]
struct TakesAnything;

impl ServerCertVerifier for TakesAnything {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

#[test]
fn a_connection_without_a_certificate_is_refused() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let a = links(
        &env,
        &authority,
        identity(&env, &authority, 1, roles("meta")),
        &Revocations::default(),
    );
    run(async {
        let (port, accepting) = accept_one(a).await;
        #[allow(deprecated, reason = "the provider the workspace builds rustls with")]
        let provider = rustls::crypto::ring::default_provider();
        let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(TakesAnything))
            .with_no_client_auth();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let stream = RealEnv::new()
            .net()
            .connect("127.0.0.1", port)
            .await
            .unwrap();
        let name = ServerName::try_from("node.urd.invalid").unwrap();
        let client = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(name, stream)
            .await;
        let refused = accepting.await.unwrap().unwrap_err();
        assert!(
            matches!(
                tls_error(&refused),
                Some(rustls::Error::NoCertificatesPresented)
            ),
            "{refused}"
        );
        if let Ok(mut client) = client {
            let mut byte = [0; 1];
            assert!(
                client.read_exact(&mut byte).await.is_err(),
                "the client reads nothing"
            );
        }
    });
}

#[test]
fn a_certificate_of_another_authority_is_refused_by_the_node_that_accepts() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let other = Authority::generate(&env).unwrap();
    let revoked = Revocations::default();
    let a = links(
        &env,
        &authority,
        identity(&env, &authority, 1, roles("meta")),
        &revoked,
    );
    // It trusts the cluster's authority, and presents another's certificate.
    let b = links(
        &env,
        &authority,
        identity(&env, &other, 2, roles("meta")),
        &revoked,
    );
    run(async {
        let (port, accepting) = accept_one(a).await;
        let opened = b.connect("127.0.0.1", port, None).await;
        let refused = accepting.await.unwrap().unwrap_err();
        assert!(
            matches!(
                tls_error(&refused),
                Some(rustls::Error::InvalidCertificate(
                    CertificateError::UnknownIssuer
                ))
            ),
            "{refused}"
        );
        assert!(opened.is_err(), "the opening fails too");
    });
}

#[test]
fn a_certificate_of_another_authority_is_refused_by_the_node_that_opens() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let other = Authority::generate(&env).unwrap();
    let revoked = Revocations::default();
    let a = links(
        &env,
        &authority,
        identity(&env, &other, 1, roles("meta")),
        &revoked,
    );
    let b = links(
        &env,
        &authority,
        identity(&env, &authority, 2, roles("meta")),
        &revoked,
    );
    run(async {
        let (port, accepting) = accept_one(a).await;
        let refused = b.connect("127.0.0.1", port, None).await.unwrap_err();
        assert!(
            matches!(
                tls_error(&refused),
                Some(rustls::Error::InvalidCertificate(
                    CertificateError::UnknownIssuer
                ))
            ),
            "{refused}"
        );
        assert!(accepting.await.unwrap().is_err());
    });
}

/// A validity that ended a day ago.
fn expired<E: Env>(env: &E) -> Validity {
    let now = env.now();
    Validity {
        not_before: now - Duration::from_hours(24 * 8),
        not_after: now - Duration::from_hours(24),
    }
}

#[test]
fn an_expired_certificate_is_refused_by_the_node_that_accepts() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let revoked = Revocations::default();
    let a = links(
        &env,
        &authority,
        identity(&env, &authority, 1, roles("meta")),
        &revoked,
    );
    let old = identity_with(&env, &authority, 2, roles("meta"), expired(&env));
    let b = links(&env, &authority, old, &revoked);
    run(async {
        let (port, accepting) = accept_one(a).await;
        let opened = b.connect("127.0.0.1", port, None).await;
        let refused = accepting.await.unwrap().unwrap_err();
        assert!(
            matches!(
                tls_error(&refused),
                Some(rustls::Error::InvalidCertificate(CertificateError::Expired))
            ),
            "{refused}"
        );
        assert!(opened.is_err());
    });
}

#[test]
fn an_expired_certificate_is_refused_by_the_node_that_opens() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let revoked = Revocations::default();
    let old = identity_with(&env, &authority, 1, roles("meta"), expired(&env));
    let a = links(&env, &authority, old, &revoked);
    let b = links(
        &env,
        &authority,
        identity(&env, &authority, 2, roles("meta")),
        &revoked,
    );
    run(async {
        let (port, accepting) = accept_one(a).await;
        let refused = b.connect("127.0.0.1", port, None).await.unwrap_err();
        assert!(
            matches!(
                tls_error(&refused),
                Some(rustls::Error::InvalidCertificate(CertificateError::Expired))
            ),
            "{refused}"
        );
        assert!(accepting.await.unwrap().is_err());
    });
}

#[test]
fn a_certificate_expires_by_the_clock_of_the_environment() {
    let env = Clocked::new();
    let authority = Authority::generate(&env).unwrap();
    let revoked = Revocations::default();
    let a = links(
        &env,
        &authority,
        identity(&env, &authority, 1, roles("meta")),
        &revoked,
    );
    let b_env = RealEnv::new();
    let b = links(
        &b_env,
        &authority,
        identity(&b_env, &authority, 2, roles("meta")),
        &revoked,
    );
    env.advance(urd_ca::NODE_LIFETIME + Duration::from_secs(1));
    run(async {
        let (port, accepting) = accept_one(a).await;
        let _ = b.connect("127.0.0.1", port, None).await;
        let refused = accepting.await.unwrap().unwrap_err();
        assert!(
            matches!(
                tls_error(&refused),
                Some(rustls::Error::InvalidCertificate(CertificateError::Expired))
            ),
            "{refused}"
        );
    });
}

#[test]
fn a_revoked_certificate_is_refused_by_the_node_that_accepts() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let b_identity = identity(&env, &authority, 2, roles("meta"));
    let mut list = Revoked::none();
    list.insert(b_identity.peer().serial.clone());
    let a = links(
        &env,
        &authority,
        identity(&env, &authority, 1, roles("meta")),
        &Revocations::new(list),
    );
    let b = links(&env, &authority, b_identity, &Revocations::default());
    run(async {
        let (port, accepting) = accept_one(a).await;
        let opened = b.connect("127.0.0.1", port, None).await;
        let refused = accepting.await.unwrap().unwrap_err();
        assert!(
            matches!(
                tls_error(&refused),
                Some(rustls::Error::InvalidCertificate(CertificateError::Revoked))
            ),
            "{refused}"
        );
        assert!(
            opened.is_err(),
            "the opening fails too: the byte of readiness never comes"
        );
    });
}

#[test]
fn a_revoked_certificate_is_refused_by_the_node_that_opens() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let a_identity = identity(&env, &authority, 1, roles("meta"));
    let revocations = Revocations::default();
    let b = links(
        &env,
        &authority,
        identity(&env, &authority, 2, roles("meta")),
        &revocations,
    );
    let mut list = Revoked::none();
    list.insert(a_identity.peer().serial.clone());
    let a = links(&env, &authority, a_identity, &Revocations::default());
    run(async {
        // Taken before the list names it, refused once it does.
        let (port, accepting) = accept_one(a.clone()).await;
        b.connect("127.0.0.1", port, None).await.unwrap();
        accepting.await.unwrap().unwrap();
        revocations.replace(list);
        let (port, accepting) = accept_one(a).await;
        let refused = b.connect("127.0.0.1", port, None).await.unwrap_err();
        assert!(
            matches!(
                tls_error(&refused),
                Some(rustls::Error::InvalidCertificate(CertificateError::Revoked))
            ),
            "{refused}"
        );
        assert!(accepting.await.unwrap().is_err());
    });
}

#[test]
fn a_certificate_of_a_removed_node_is_refused_whatever_its_serial() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    // The list names the nodes, never the serials of their certificates.
    let mut a_list = Revoked::none();
    a_list.insert_node(node(2));
    let mut b_list = Revoked::none();
    b_list.insert_node(node(1));
    let a = links(
        &env,
        &authority,
        identity(&env, &authority, 1, roles("meta")),
        &Revocations::new(a_list),
    );
    let b = links(
        &env,
        &authority,
        identity(&env, &authority, 2, roles("meta")),
        &Revocations::default(),
    );
    let b_refusing = links(
        &env,
        &authority,
        identity(&env, &authority, 2, roles("meta")),
        &Revocations::new(b_list),
    );
    let a_open = links(
        &env,
        &authority,
        identity(&env, &authority, 1, roles("meta")),
        &Revocations::default(),
    );
    run(async {
        let (port, accepting) = accept_one(a).await;
        let _ = b.connect("127.0.0.1", port, None).await;
        let refused = accepting.await.unwrap().unwrap_err();
        assert!(
            matches!(
                tls_error(&refused),
                Some(rustls::Error::InvalidCertificate(CertificateError::Revoked))
            ),
            "{refused}"
        );
        let (port, accepting) = accept_one(a_open).await;
        let refused = b_refusing
            .connect("127.0.0.1", port, None)
            .await
            .unwrap_err();
        assert!(
            matches!(
                tls_error(&refused),
                Some(rustls::Error::InvalidCertificate(CertificateError::Revoked))
            ),
            "{refused}"
        );
        assert!(accepting.await.unwrap().is_err());
    });
}

#[test]
fn a_link_to_another_node_than_the_one_expected_is_refused() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let revoked = Revocations::default();
    let a = links(
        &env,
        &authority,
        identity(&env, &authority, 1, roles("meta")),
        &revoked,
    );
    let b = links(
        &env,
        &authority,
        identity(&env, &authority, 2, roles("meta")),
        &revoked,
    );
    run(async {
        let (port, _accepting) = accept_one(a).await;
        match b.connect("127.0.0.1", port, Some(node(3))).await {
            Err(LinkError::OtherNode { expected, found }) => {
                assert_eq!((expected, found), (node(3), node(1)));
            }
            other => panic!("a link to another node: {other:?}"),
        }
    });
}

#[test]
fn a_renewed_certificate_serves_the_next_handshakes() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let revoked = Revocations::default();
    let a = links(
        &env,
        &authority,
        identity(&env, &authority, 1, roles("meta")),
        &revoked,
    );
    let b = links(
        &env,
        &authority,
        identity(&env, &authority, 2, roles("meta")),
        &revoked,
    );
    let renewed = identity(&env, &authority, 1, roles("meta"));
    let serial = renewed.peer().serial.clone();
    assert!(
        a.renew(identity(&env, &authority, 5, roles("meta")))
            .is_err(),
        "a certificate of another node"
    );
    a.renew(renewed).unwrap();
    run(async {
        let (port, accepting) = accept_one(a).await;
        let opened = b.connect("127.0.0.1", port, None).await.unwrap();
        assert_eq!(opened.peer().serial, serial);
        accepting.await.unwrap().unwrap();
    });
}
