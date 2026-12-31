//! TLS: a server whose configuration names a certificate and a key serves its repositories
//! over TLS only, offers HTTP/2 and HTTP/1.1, refuses at its start a certificate or a key
//! it can't use, and takes sign-ins at the names of its certificate alone when it is given
//! no addresses.
//!
//! The certificates in `tests/fixtures/` are for these tests only: an authority, and a
//! certificate it signed for `localhost` and `127.0.0.1`, with its key, valid until 2126.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "the fixtures are files of the source tree"
)]

use crate::common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::keys::TestKey;
use common::signin::sign_in;
use common::{Running, folder_with, raw, run, write_file};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use urd_engine::{RefName, RepoApi};
use urd_env::{Env, Net, RealEnv};
use urd_rpc::RemoteClient;
use urdd::users;
use urdd::{Config, Options, ServeError, Server, Tls};

/// The file `name` of the fixtures.
fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

/// A data folder with the repository `mono`, configured for TLS with the fixtures.
async fn folder() -> (common::Scratch, PathBuf) {
    let config = Config {
        tls: Some(Tls {
            cert: "cert.pem".into(),
            key: "key.pem".into(),
        }),
        ..Config::default()
    };
    let (scratch, dir) = folder_with(&config, &["mono"]).await;
    for name in ["cert.pem", "key.pem"] {
        write_file(&dir.join(name), &std::fs::read(fixture(name)).unwrap());
    }
    (scratch, dir)
}

/// A client of TLS that trusts the fixtures' authority, and offers `alpn`.
fn connector(alpn: &[&[u8]]) -> tokio_rustls::TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    let ca = std::fs::read(fixture("ca.pem")).unwrap();
    for cert in CertificateDer::pem_slice_iter(&ca) {
        roots.add(cert.unwrap()).unwrap();
    }
    #[allow(deprecated, reason = "the provider the server uses")]
    let provider = rustls::crypto::ring::default_provider();
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();
    tokio_rustls::TlsConnector::from(Arc::new(config))
}

/// Sends `request` over TLS to `port`, offering HTTP/1.1, and reads the answer to its end.
async fn over_tls(port: u16, request: &[u8]) -> String {
    let stream = RealEnv::new()
        .net()
        .connect("127.0.0.1", port)
        .await
        .unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let mut stream = connector(&[b"http/1.1"])
        .connect(name, stream)
        .await
        .unwrap();
    stream.write_all(request).await.unwrap();
    let mut answer = Vec::new();
    // A server may close without a close_notify after `connection: close`.
    let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut answer)).await;
    String::from_utf8_lossy(&answer).into_owned()
}

#[test]
fn a_server_with_a_certificate_serves_over_tls() {
    run(async {
        let (_scratch, dir) = folder().await;
        let server = Running::start(&dir).await;
        let health = over_tls(
            server.port,
            b"GET /healthz HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(health.starts_with("HTTP/1.1 200"), "{health}");
        // A call of a repository, in Connect's JSON.
        let request = format!(
            "POST /mono/urd.repo.v1.Repo/HasContents HTTP/1.1\r\nhost: localhost\r\n\
             authorization: Bearer {}\r\ncontent-type: application/json\r\n\
             content-length: 2\r\nconnection: close\r\n\r\n{{}}",
            server.token.as_str()
        );
        let call = over_tls(server.port, request.as_bytes()).await;
        assert!(call.starts_with("HTTP/1.1 200"), "{call}");
        // HTTP/2 is offered, for gRPC.
        let stream = RealEnv::new()
            .net()
            .connect("127.0.0.1", server.port)
            .await
            .unwrap();
        let stream = connector(&[b"h2", b"http/1.1"])
            .connect(ServerName::try_from("localhost").unwrap(), stream)
            .await
            .unwrap();
        assert_eq!(stream.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
        drop(stream);
        // Plain HTTP gets no answer.
        let plain = raw(
            server.port,
            b"GET /healthz HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n",
            Duration::from_secs(10),
        )
        .await;
        assert!(!plain.contains("200"), "{plain}");
        server.stop().await;
    });
}

/// The fixtures' authority, as roots of trust.
fn fixture_roots() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    let ca = std::fs::read(fixture("ca.pem")).unwrap();
    for cert in CertificateDer::pem_slice_iter(&ca) {
        roots.add(cert.unwrap()).unwrap();
    }
    roots
}

#[test]
fn a_client_of_an_https_url_calls_the_server_once_its_certificate_checks() {
    run(async {
        let (_scratch, dir) = folder().await;
        let server = Running::start(&dir).await;
        let env = RealEnv::new();
        let main = RefName::new("main").unwrap();
        for host in ["localhost", "127.0.0.1"] {
            let url = format!("https://{host}:{}/mono", server.port);
            let client = RemoteClient::with_roots(&env, &url, fixture_roots())
                .unwrap()
                .with_token(&server.token);
            assert_eq!(client.reference(&main).await.unwrap(), None, "{url}");
            assert_eq!(client.has_contents(&[]).await.unwrap(), Vec::<bool>::new());
        }
        // An authority it does not trust: no call gets through, and the failure says why.
        let url = format!("https://localhost:{}/mono", server.port);
        let untrusting = RemoteClient::with_roots(&env, &url, rustls::RootCertStore::empty())
            .unwrap()
            .with_timeout(Duration::from_secs(10))
            .with_token(&server.token);
        match untrusting.reference(&main).await {
            Err(urd_engine::Error::Transport(transport)) => {
                assert!(transport.detail.contains("certificate"), "{transport:?}");
            }
            other => panic!("{other:?}"),
        }
        // Plain http to a server of TLS gets nothing either.
        let plain = server
            .bare_client("mono")
            .with_timeout(Duration::from_secs(10))
            .with_token(&server.token);
        assert!(plain.reference(&main).await.is_err());
        server.stop().await;
    });
}

#[test]
fn tls_serves_any_address_without_the_flag() {
    run(async {
        let config = Config {
            listen: "0.0.0.0:7700".parse().unwrap(),
            tls: Some(Tls {
                cert: fixture("cert.pem"),
                key: fixture("key.pem"),
            }),
            ..Config::default()
        };
        let (_scratch, dir) = folder_with(&config, &[]).await;
        drop(
            Server::open(RealEnv::new(), &dir, Options::default())
                .await
                .unwrap(),
        );
    });
}

#[test]
fn a_certificate_or_key_that_cant_be_used_is_refused_at_the_start() {
    run(async {
        for (cert, key) in [
            ("missing.pem", "key.pem"),
            ("cert.pem", "missing.pem"),
            ("key.pem", "key.pem"),
            ("cert.pem", "cert.pem"),
            // The authority's certificate does not go with the server's key.
            ("ca.pem", "key.pem"),
        ] {
            let config = Config {
                tls: Some(Tls {
                    cert: fixture(cert),
                    key: fixture(key),
                }),
                ..Config::default()
            };
            let (_scratch, dir) = folder_with(&config, &[]).await;
            let error = Server::open(RealEnv::new(), &dir, Options::default())
                .await
                .unwrap_err();
            assert!(
                matches!(error, ServeError::Tls(_)),
                "{cert}, {key}: {error:?}"
            );
        }
    });
}

#[test]
fn a_file_of_tls_is_read_up_to_a_mebibyte_and_no_further() {
    run(async {
        let (_scratch, dir) = folder().await;
        let limit = 1 << 20;
        // Lines outside the certificate are no part of it.
        let mut cert = std::fs::read(fixture("cert.pem")).unwrap();
        cert.resize(limit, b'\n');
        write_file(&dir.join("cert.pem"), &cert);
        drop(
            Server::open(RealEnv::new(), &dir, Options::default())
                .await
                .unwrap(),
        );
        cert.push(b'\n');
        write_file(&dir.join("cert.pem"), &cert);
        let error = Server::open(RealEnv::new(), &dir, Options::default())
            .await
            .unwrap_err();
        let too_large = format!("{} bytes, more than the {limit} read", limit + 1);
        assert!(
            matches!(&error, ServeError::Tls(why) if why.ends_with(&too_large)),
            "{error:?}"
        );
    });
}

/// The answer to a request of a challenge for ada and `key`, sent over TLS to `port` as if
/// the server were called by the address `host`.
async fn challenge_as(port: u16, host: &str, key: &TestKey) -> String {
    let body = format!("{{\"user\":\"ada\",\"publicKey\":\"{}\"}}", key.line());
    let request = format!(
        "POST /urd.auth.v1.Auth/Challenge HTTP/1.1\r\nhost: {host}\r\n\
         content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    over_tls(port, request.as_bytes()).await
}

#[test]
fn a_server_of_tls_takes_sign_ins_at_the_names_of_its_certificate_alone() {
    run(async {
        let (_scratch, dir) = folder().await;
        let env = RealEnv::new();
        let key = TestKey::new(1, "ada@laptop");
        users::add(&env, &dir, "ada", "urdd").await.unwrap();
        users::add_key(
            &env,
            &dir,
            "ada",
            &key.line(),
            ["*".to_owned()].into(),
            None,
            "urdd",
        )
        .await
        .unwrap();
        // No `[login] addresses`: the certificate names `localhost`.
        let server = Running::start(&dir).await;
        let port = server.port;
        let url = format!("https://localhost:{port}/mono");
        let client = RemoteClient::with_roots(&env, &url, fixture_roots()).unwrap();
        let signed = sign_in(&client, "ada", &key).await.unwrap();
        assert_eq!(signed.fingerprint, key.fingerprint());
        // The name alone, as the URL of the port of HTTPS names it.
        let bare = challenge_as(port, "localhost", &key).await;
        assert!(bare.starts_with("HTTP/1.1 200"), "{bare}");
        assert!(bare.contains("\"address\":\"localhost\""), "{bare}");
        // Neither another name nor an address of IP, which no name of it is.
        for host in [format!("evil.example:{port}"), format!("127.0.0.1:{port}")] {
            let answer = challenge_as(port, &host, &key).await;
            assert!(
                answer.contains("permission_denied") && answer.contains("localhost"),
                "{host}: {answer}"
            );
        }
        server.stop().await;
    });
}
