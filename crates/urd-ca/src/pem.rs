//! The armor of PEM files, as RFC 7468 writes it: a label's begin line, the bytes in base64
//! of the standard alphabet, 64 characters a line, and its end line. Reading is left to
//! `rustls-pki-types`, which every PEM file of the workspace is read with.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use zeroize::Zeroizing;

/// The label of a certificate.
pub(crate) const CERTIFICATE: &str = "CERTIFICATE";

/// The label of a private key in PKCS#8.
pub(crate) const PRIVATE_KEY: &str = "PRIVATE KEY";

/// `bytes` armored under `label`, in memory wiped once dropped, as a key's text must be.
pub(crate) fn encode(label: &str, bytes: &[u8]) -> Zeroizing<String> {
    let body = Zeroizing::new(STANDARD.encode(bytes));
    let mut text = Zeroizing::new(String::with_capacity(body.len() + body.len() / 64 + 64));
    text.push_str("-----BEGIN ");
    text.push_str(label);
    text.push_str("-----\n");
    for line in body.as_bytes().chunks(64) {
        // Base64 is ASCII: every chunk is text.
        text.push_str(std::str::from_utf8(line).unwrap_or_default());
        text.push('\n');
    }
    text.push_str("-----END ");
    text.push_str(label);
    text.push_str("-----\n");
    text
}
