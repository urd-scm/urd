//! What a node of a cluster reads from others: the text of a join token and the public key
//! of the node that joins, which the authority's node reads from anyone who joins before
//! any other check; the list of revoked certificates; and the names of a certificate a
//! handshake presents, once webpki has read it.
//!
//! None of them may panic. A token it takes has one form: its text, written again, is the
//! text it read, spaces around it aside. A key it takes is its 32 bytes. A serial or a
//! removed node of the list, a node and roles, written again, read back to themselves. A
//! certificate that names a node gives it one role at least, and the serial webpki read.

#![no_main]

use libfuzzer_sys::fuzz_target;
use rustls_pki_types::CertificateDer;
use urd_ca::{JoinToken, NodeId, Peer, PublicKey, Revoked, Roles, Serial};

fuzz_target!(|bytes: &[u8]| {
    if let Ok(text) = std::str::from_utf8(bytes) {
        check_text(text);
    }
    if let Ok(key) = PublicKey::from_bytes(bytes) {
        assert_eq!(key.to_bytes().as_slice(), bytes);
    }
    check_cert(bytes);
});

fn check_text(text: &str) {
    if let Ok(token) = JoinToken::parse(text) {
        assert_eq!(token.expose().as_str(), text.trim());
    }
    if let Ok(revoked) = Revoked::parse(text) {
        for serial in revoked.iter() {
            assert_eq!(serial.to_string().parse::<Serial>().as_ref(), Ok(serial));
        }
        for node in revoked.nodes() {
            assert_eq!(node.to_string().parse::<NodeId>().as_ref(), Ok(node));
            assert!(revoked.contains_node(*node));
        }
    }
    if let Ok(node) = text.parse::<NodeId>() {
        assert_eq!(node.to_string().parse::<NodeId>(), Ok(node));
    }
    if let Ok(roles) = text.parse::<Roles>() {
        assert_eq!(roles.to_string().parse::<Roles>(), Ok(roles));
    }
}

fn check_cert(bytes: &[u8]) {
    let der = CertificateDer::from(bytes);
    let Ok(cert) = webpki::EndEntityCert::try_from(&der) else {
        return;
    };
    if let Ok(peer) = Peer::from_cert(&cert) {
        assert!(peer.roles.iter().next().is_some());
        assert_eq!(peer.node.to_string().parse::<NodeId>(), Ok(peer.node));
        assert_eq!(peer.serial.as_bytes(), cert.serial());
    }
}
