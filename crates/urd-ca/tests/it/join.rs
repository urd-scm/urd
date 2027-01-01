//! The transport of a join: the authority pinned by the token's fingerprint, and the check
//! of the certificate a join gives.

use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::pem::PemObject as _;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_rustls::LazyConfigAcceptor;
use urd_ca::{Authority, Fingerprint, Roles, SecretKey, Validity, join};
use urd_env::{Env, Listener as _, Net as _, RealEnv};

use crate::{identity, node, run};

fn roles(text: &str) -> Roles {
    text.parse().unwrap()
}

/// Serves one join with `config` on a port of the loopback, after a look at its greeting:
/// answers `pong` to `ping`. Gives the port, and whether the greeting was a join's.
async fn serve_join(
    config: Arc<rustls::ServerConfig>,
) -> (u16, tokio::task::JoinHandle<Result<bool, std::io::Error>>) {
    let listener = RealEnv::new().net().bind(0).await.unwrap();
    let port = listener.local_port().unwrap();
    let serving = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let start = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream).await?;
        let is_join = join::is_join(&start.client_hello());
        let mut tls = start.into_stream(config).await?;
        let mut got = [0; 4];
        tls.read_exact(&mut got).await?;
        tls.write_all(b"pong").await?;
        tls.flush().await?;
        Ok(is_join)
    });
    (port, serving)
}

#[test]
fn a_join_reaches_the_authority_the_token_names() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let config = join::server_config(env.clone(), &authority).unwrap();
    run(async {
        let (port, serving) = serve_join(config).await;
        let (mut tls, cert) = join::connect(&env, "127.0.0.1", port, authority.fingerprint())
            .await
            .unwrap();
        assert_eq!(&cert, authority.cert(), "the authority's own certificate");
        tls.write_all(b"ping").await.unwrap();
        tls.flush().await.unwrap();
        let mut got = [0; 4];
        tls.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"pong");
        assert!(serving.await.unwrap().unwrap(), "the greeting is a join's");
    });
}

#[test]
fn a_join_to_another_authority_than_the_token_names_is_refused() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let other = Authority::generate(&env).unwrap();
    let config = join::server_config(env.clone(), &other).unwrap();
    run(async {
        let (port, serving) = serve_join(config).await;
        let refused = join::connect(&env, "127.0.0.1", port, authority.fingerprint()).await;
        assert!(
            refused.is_err(),
            "the node that joins refuses the other authority"
        );
        assert!(serving.await.unwrap().is_err(), "nothing was sent");
    });
}

#[test]
fn a_join_through_a_node_that_is_not_the_authority_is_refused() {
    // A node of the cluster, with a certificate the authority signed, that answers a join
    // with its own certificate: it never holds the authority's key, and gets no token.
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let member = identity(&env, &authority, 3, roles("meta"));
    #[allow(deprecated, reason = "the provider the workspace builds rustls with")]
    let provider = rustls::crypto::ring::default_provider();
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![member.cert().clone(), authority.cert().clone()],
            rustls::pki_types::PrivateKeyDer::from_pem_slice(member.key().to_pem().as_bytes())
                .unwrap(),
        )
        .unwrap();
    config.alpn_protocols = vec![join::JOIN_ALPN.to_vec()];
    run(async {
        let (port, serving) = serve_join(Arc::new(config)).await;
        assert!(
            join::connect(&env, "127.0.0.1", port, authority.fingerprint())
                .await
                .is_err()
        );
        assert!(serving.await.unwrap().is_err());
    });
}

#[test]
fn a_certificate_a_join_gives_is_checked_in_full() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let other = Authority::generate(&env).unwrap();
    let key = SecretKey::generate(&env).unwrap();
    let now = Validity::from_now(env.now(), urd_ca::NODE_LIFETIME);
    let issued = authority
        .issue(&env, node(4), roles("meta"), &key.public(), now)
        .unwrap();
    let check = |cert, n, key: &SecretKey, validity| {
        join::check_issued(
            &env,
            authority.cert(),
            cert,
            (node(n), &key.public()),
            validity,
        )
    };
    let peer = check(&issued.cert, 4, &key, issued.validity).unwrap();
    assert_eq!(peer.roles, roles("meta"));
    assert!(
        check(&issued.cert, 5, &key, now).is_err(),
        "for another node"
    );
    let another_key = SecretKey::generate(&env).unwrap();
    assert!(
        check(&issued.cert, 4, &another_key, now).is_err(),
        "of another key"
    );
    let forged = other
        .issue(&env, node(4), roles("meta"), &key.public(), now)
        .unwrap();
    assert!(
        check(&forged.cert, 4, &key, now).is_err(),
        "signed by another authority"
    );
    let past = Validity::from_now(
        env.now() - Duration::from_hours(48),
        Duration::from_hours(24),
    );
    let old = authority
        .issue(&env, node(4), roles("meta"), &key.public(), past)
        .unwrap();
    assert!(check(&old.cert, 4, &key, past).is_err(), "expired");
}

#[test]
fn a_certificate_said_to_hold_longer_or_shorter_than_it_does_is_refused() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let key = SecretKey::generate(&env).unwrap();
    let validity = Validity::from_now(env.now(), urd_ca::NODE_LIFETIME);
    let issued = authority
        .issue(&env, node(4), roles("meta"), &key.public(), validity)
        .unwrap();
    let second = Duration::from_secs(1);
    let said = [
        (validity.not_before, validity.not_after + second),
        (validity.not_before, validity.not_after - second),
        (validity.not_before + second, validity.not_after),
        (validity.not_before - second, validity.not_after),
    ];
    for (not_before, not_after) in said {
        let claimed = Validity {
            not_before,
            not_after,
        };
        assert!(
            join::check_issued(
                &env,
                authority.cert(),
                &issued.cert,
                (node(4), &key.public()),
                claimed
            )
            .is_err(),
            "{claimed:?} taken for {validity:?}"
        );
    }
}

#[test]
fn the_fingerprint_shows_as_sha256_in_hexadecimal() {
    let shown = Fingerprint([0xab; 32]).to_string();
    assert_eq!(shown, format!("sha256:{}", "ab".repeat(32)));
}
