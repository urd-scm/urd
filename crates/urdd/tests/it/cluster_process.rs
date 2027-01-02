//! The cluster between two programs: `urdd cluster init` on one folder, `urdd serve --join`
//! on another with a token from a file, links both ways, and each refusal: a token used
//! twice, a connection with no certificate, a node of another cluster, a node removed.
//! Then the logs of both servers, and what every command said, are read: no key, no token.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "these tests run the program, and signal it by the id of the process they started"
)]

use crate::common;

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use common::{Scratch, read_file, run, write_file};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::io::AsyncReadExt as _;
use urd_env::{Env as _, Net as _, RealEnv};

/// The program, with `args`, to its end.
pub(crate) fn urdd(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_urdd"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// What every command said, on either output but the token's, for the check of the logs.
#[derive(Default)]
pub(crate) struct Said(pub(crate) String);

impl Said {
    /// Runs the program with `args`, keeps what it said, and gives its outcome.
    pub(crate) fn urdd(&mut self, args: &[&str]) -> Output {
        let output = urdd(args);
        self.0.push_str(&String::from_utf8_lossy(&output.stdout));
        self.0.push_str(&String::from_utf8_lossy(&output.stderr));
        output
    }
}

/// A data folder `name` in `scratch`, made by the program, that serves its cluster: every
/// address on a port of the loopback the system picks.
pub(crate) fn made(scratch: &Scratch, name: &str) -> PathBuf {
    let dir = scratch.dir.join(name);
    let made = urdd(&[
        "init",
        dir.to_str().unwrap(),
        "--listen",
        "127.0.0.1:0",
        "--admin",
        "127.0.0.1:0",
    ]);
    assert!(made.status.success(), "{made:?}");
    let file = dir.join("urdd.toml");
    let text = String::from_utf8(read_file(&file).unwrap()).unwrap();
    let text = text.replace("# listen = \"0.0.0.0:7702\"", "listen = \"127.0.0.1:0\"");
    write_file(&file, text.as_bytes());
    dir
}

/// The program serving the folder `dir`, with `more` arguments, its log kept.
pub(crate) fn serve(dir: &Path, more: &[&str]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_urdd"))
        .arg("serve")
        .arg(dir)
        .args(more)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// The cluster address of the server of `dir`, once it says it serves.
pub(crate) fn cluster_address(dir: &Path, server: &mut Child) -> String {
    for _ in 0..3000 {
        if let Some(status) = server.try_wait().unwrap() {
            let mut log = String::new();
            server
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut log)
                .unwrap();
            panic!("the server ended before it served: {status}: {log}");
        }
        if let Ok(text) = read_file(&dir.join("serving")) {
            let text = String::from_utf8(text).unwrap();
            if let Some(at) = text
                .lines()
                .find_map(|line| line.strip_prefix("cluster = "))
            {
                return at.trim_matches('"').to_owned();
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the server never said it served its cluster");
}

/// Stops `child`, a process this test started, with SIGTERM, and gives its log.
pub(crate) fn stopped(child: Child) -> String {
    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let output = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The node the folder `dir` is, as `urdd cluster show` says.
pub(crate) fn node_of(said: &mut Said, dir: &Path) -> String {
    let shown = said.urdd(&["cluster", "show", "--dir", dir.to_str().unwrap()]);
    assert!(shown.status.success(), "{shown:?}");
    String::from_utf8(shown.stdout)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("node "))
        .unwrap()
        .to_owned()
}

/// The bodies of the private keys in PEM that the file `path` holds, each on one line.
fn keys_in(path: &Path) -> Vec<String> {
    let text = String::from_utf8(read_file(path).unwrap()).unwrap();
    let mut keys = Vec::new();
    let mut body: Option<String> = None;
    for line in text.lines() {
        let line = line.trim_matches(|c| c == '"' || c == ' ');
        if line.ends_with("-----BEGIN PRIVATE KEY-----") {
            body = Some(String::new());
        } else if line.starts_with("-----END PRIVATE KEY-----") {
            keys.extend(body.take());
        } else if let Some(body) = &mut body {
            body.push_str(line);
        }
    }
    assert!(!keys.is_empty(), "no key in {}", path.display());
    keys
}

/// Whether `log` holds 16 characters in a row of `secret`.
fn leaks(log: &str, secret: &str) -> bool {
    let secret: Vec<char> = secret.chars().collect();
    secret
        .windows(16)
        .any(|run| log.contains(&run.iter().collect::<String>()))
}

#[test]
fn two_programs_join_talk_over_links_and_refuse_the_rest() {
    let scratch = Scratch::new();
    let mut said = Said::default();
    let a = made(&scratch, "a");
    let a_arg = a.to_str().unwrap();
    let init = said.urdd(&["cluster", "init", "--dir", a_arg]);
    assert!(init.status.success(), "{init:?}");
    let minted = urdd(&["cluster", "join-token", "--roles", "store", "--dir", a_arg]);
    assert!(minted.status.success(), "{minted:?}");
    said.0.push_str(&String::from_utf8_lossy(&minted.stderr));
    let token = String::from_utf8(minted.stdout).unwrap().trim().to_owned();
    assert!(token.starts_with("urdjoin1_"), "{token}");
    let token_file = scratch.dir.join("token");
    write_file(&token_file, format!("{token}\n").as_bytes());
    let token_arg = token_file.to_str().unwrap();

    let mut server_a = serve(&a, &[]);
    let at_a = cluster_address(&a, &mut server_a);
    let b = made(&scratch, "b");
    let b_arg = b.to_str().unwrap();
    let mut server_b = serve(&b, &["--join", &at_a, "--token-file", token_arg]);
    let at_b = cluster_address(&b, &mut server_b);
    let (node_a, node_b) = (node_of(&mut said, &a), node_of(&mut said, &b));

    // Both ways, each side knowing the other.
    let hello = said.urdd(&["cluster", "hello", &at_a, "--dir", b_arg]);
    assert!(hello.status.success(), "{hello:?}");
    let text = String::from_utf8_lossy(&hello.stdout);
    assert!(
        text.contains(&format!(
            "node {node_a} (api,store,meta,cache,derive) answered"
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!("sees this node as {node_b} (store)")),
        "{text}"
    );
    let hello = said.urdd(&["cluster", "hello", &at_b, "--dir", a_arg]);
    assert!(hello.status.success(), "{hello:?}");
    assert!(
        String::from_utf8_lossy(&hello.stdout).contains(&format!("sees this node as {node_a}"))
    );

    // The token, used, joins no other node.
    let d = made(&scratch, "d");
    let twice = said.urdd(&[
        "cluster",
        "join",
        &at_a,
        "--token-file",
        token_arg,
        "--dir",
        d.to_str().unwrap(),
    ]);
    assert!(!twice.status.success());
    assert!(
        String::from_utf8_lossy(&twice.stderr).contains("permission_denied"),
        "{twice:?}"
    );

    // No certificate: refused.
    assert!(!run(reads_a_byte_without_a_certificate(&at_a)));

    // A node of another cluster: refused.
    let c = made(&scratch, "c");
    let c_arg = c.to_str().unwrap();
    assert!(
        said.urdd(&["cluster", "init", "--dir", c_arg])
            .status
            .success()
    );
    let other = said.urdd(&["cluster", "hello", &at_a, "--dir", c_arg]);
    assert!(!other.status.success(), "{other:?}");

    // Removed through the running server: refused at once, no wait for it to read its list.
    let removed = said.urdd(&["cluster", "remove-node", &node_b, "--dir", a_arg]);
    assert!(removed.status.success(), "{removed:?}");
    let told = String::from_utf8_lossy(&removed.stdout).into_owned();
    assert!(told.contains("by the server, at once"), "{told}");
    let hello = said.urdd(&["cluster", "hello", &at_a, "--dir", b_arg]);
    assert!(
        !hello.status.success(),
        "the removed node still links: {hello:?}"
    );

    let logs = [stopped(server_a), stopped(server_b), said.0];
    let joined_log = &logs[1];
    assert!(joined_log.contains("joined the cluster"), "{joined_log}");
    let mut secrets = vec![token["urdjoin1_".len()..].to_owned()];
    secrets.extend(keys_in(&a.join("cluster/authority/key.pem")));
    secrets.extend(keys_in(&a.join("cluster/node.toml")));
    secrets.extend(keys_in(&b.join("cluster/node.toml")));
    for log in &logs {
        for secret in &secrets {
            assert!(!leaks(log, secret), "a secret in the log: {log}");
        }
    }
}

/// Whether a connection with no certificate to the cluster at `address` reads the byte that
/// says a link is ready.
async fn reads_a_byte_without_a_certificate(address: &str) -> bool {
    #[allow(deprecated, reason = "the provider the workspace builds rustls with")]
    let provider = rustls::crypto::ring::default_provider();
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(TakesAnything))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let (host, port) = urdd::cluster::split_address(address).unwrap();
    let stream = RealEnv::new().net().connect(&host, port).await.unwrap();
    let name = ServerName::try_from("node.urd.invalid").unwrap();
    let Ok(mut tls) = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await
    else {
        return false;
    };
    let mut byte = [0; 1];
    matches!(
        tokio::time::timeout(Duration::from_secs(10), tls.read(&mut byte)).await,
        Ok(Ok(1))
    )
}

/// A check of the server that takes any certificate: this client is refused on its own side.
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
