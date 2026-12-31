//! TLS: the server's certificate chain and private key, read from the files the
//! configuration names, into what accepts each connection; and the DNS names of its
//! certificate, the addresses a client may name the server by.
//!
//! The server offers HTTP/2 and HTTP/1.1 by ALPN, so that gRPC, which needs HTTP/2, and
//! clients of HTTP/1.1 all reach it. TLS 1.2 and 1.3, with rustls's safe defaults and the
//! `ring` provider; no client certificates.

use std::path::Path;
use std::sync::Arc;

use rustls::ServerConfig;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::TlsAcceptor;
use urd_env::{Env, File as _, Fs, OpenOptions};

use crate::config::Tls;

/// The largest file of a certificate or a key read: 1 MiB.
const MAX_FILE_LEN: u64 = 1 << 20;

/// What accepts the connections of TLS, from the files `tls` names, relative to the data
/// folder `dir`; and the DNS names of the server's certificate (see [`dns_names`]).
///
/// # Errors
///
/// A line that says what is wrong: a file that can't be read, holds no certificate or no
/// key, or a key that does not go with the certificate.
pub(crate) async fn acceptor<E: Env>(
    env: &E,
    dir: &Path,
    tls: &Tls,
) -> Result<(TlsAcceptor, Vec<String>), String> {
    let (cert_file, key_file) = (dir.join(&tls.cert), dir.join(&tls.key));
    let cert = read(env, &cert_file).await?;
    let key = read(env, &key_file).await?;
    let certs = CertificateDer::pem_slice_iter(&cert)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("{}: {error}", cert_file.display()))?;
    if certs.is_empty() {
        return Err(format!("{}: no certificate in it", cert_file.display()));
    }
    let names = certs.first().map_or_else(Vec::new, dns_names);
    let key = PrivateKeyDer::from_pem_slice(&key)
        .map_err(|error| format!("{}: no private key: {error}", key_file.display()))?;
    #[allow(
        deprecated,
        reason = "ring offers no post-quantum key exchange; the provider that does, aws-lc-rs, \
                  carries a licence outside those this project takes"
    )]
    let provider = rustls::crypto::ring::default_provider();
    let mut config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|error| {
            format!(
                "{} and {}: {error}",
                cert_file.display(),
                key_file.display()
            )
        })?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok((TlsAcceptor::from(Arc::new(config)), names))
}

/// The DNS names of the certificate `cert`, in lower case, as its subject's alternative
/// names give them: none of a wildcard, which names no one address, nor any address of IP.
/// None if the certificate does not read.
fn dns_names(cert: &CertificateDer<'_>) -> Vec<String> {
    let Ok(cert) = webpki::EndEntityCert::try_from(cert) else {
        return Vec::new();
    };
    cert.valid_dns_names()
        .filter(|name| !name.starts_with('*'))
        .map(str::to_ascii_lowercase)
        .collect()
}

/// The bytes of the file `path`.
async fn read<E: Env>(env: &E, path: &Path) -> Result<Vec<u8>, String> {
    let (fs, at) = (env.fs().clone(), path.to_path_buf());
    env.blocking(move || {
        let file = fs.open(&at, &OpenOptions::read_only())?;
        let len = file.len()?;
        if len > MAX_FILE_LEN {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{len} bytes, more than the {MAX_FILE_LEN} read"),
            ));
        }
        let mut bytes = vec![0; usize::try_from(len).unwrap_or(usize::MAX)];
        file.read_exact_at(&mut bytes, 0)?;
        Ok(bytes)
    })
    .await
    .map_err(|error| format!("can't read {}: {error}", path.display()))
}
