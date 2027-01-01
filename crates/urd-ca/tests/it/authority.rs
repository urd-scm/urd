//! The authority: made, written and read back, and the certificates it makes.

use std::time::{Duration, UNIX_EPOCH};

use urd_ca::{Authority, Fingerprint, Peer, Role, Roles, SecretKey, Validity};
use urd_env::{Env, RealEnv};
use webpki::KeyUsage;

use crate::node;

#[test]
fn an_authority_reads_back_as_it_was_written() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let read = Authority::from_pem(
        authority.cert_pem().as_bytes(),
        authority.key_pem().as_bytes(),
    )
    .unwrap();
    assert_eq!(read.fingerprint(), authority.fingerprint());
    assert_eq!(read.cert(), authority.cert());
    assert_eq!(
        authority.fingerprint(),
        Fingerprint::of(authority.cert()),
        "the fingerprint is the SHA-256 of the certificate"
    );
}

#[test]
fn an_authority_is_refused_with_another_key() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let other = Authority::generate(&env).unwrap();
    assert!(
        Authority::from_pem(authority.cert_pem().as_bytes(), other.key_pem().as_bytes()).is_err()
    );
    assert!(Authority::from_pem(b"nothing", authority.key_pem().as_bytes()).is_err());
    assert!(Authority::from_pem(authority.cert_pem().as_bytes(), b"nothing").is_err());
}

#[test]
fn a_node_certificate_chains_to_the_authority_and_names_the_node() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let key = SecretKey::generate(&env).unwrap();
    let roles = Roles::NONE.with(Role::Meta).with(Role::Store);
    let validity = Validity::from_now(env.now(), urd_ca::NODE_LIFETIME);
    let issued = authority
        .issue(&env, node(0xabc), roles, &key.public(), validity)
        .unwrap();
    let anchor = webpki::anchor_from_trusted_cert(authority.cert()).unwrap();
    let cert = webpki::EndEntityCert::try_from(&issued.cert).unwrap();
    let now = rustls::pki_types::UnixTime::since_unix_epoch(
        env.now().duration_since(UNIX_EPOCH).unwrap(),
    );
    for usage in [KeyUsage::client_auth(), KeyUsage::server_auth()] {
        cert.verify_for_usage(
            &[webpki::ring::ED25519],
            std::slice::from_ref(&anchor),
            &[],
            now,
            usage,
            None,
            None,
        )
        .unwrap();
    }
    let uris: Vec<&str> = cert.valid_uri_names().collect();
    assert_eq!(
        uris,
        [
            "urd://node/0000000000000abc",
            "urd://role/store",
            "urd://role/meta"
        ],
        "the names are as documented"
    );
    let peer = Peer::from_cert(&cert).unwrap();
    assert_eq!(peer.node, node(0xabc));
    assert_eq!(peer.roles, roles);
    assert_eq!(peer.serial, issued.serial);
    assert_eq!(issued.serial.as_bytes().len(), 16);
    assert!((1..=0x7f).contains(&issued.serial.as_bytes()[0]));
    assert_eq!(
        cert.subject_public_key_info().as_ref(),
        key.public().subject_public_key_info()
    );
}

#[test]
fn a_node_certificate_lasts_seven_days_from_five_minutes_back() {
    let env = RealEnv::new();
    let now = env.now();
    let validity = Validity::from_now(now, urd_ca::NODE_LIFETIME);
    let life = validity
        .not_after
        .duration_since(validity.not_before)
        .unwrap();
    assert_eq!(life, Duration::from_hours(24 * 7) + Duration::from_mins(5));
    assert!(validity.not_before < now && now < validity.not_after);
    let renewal = validity.renewal();
    assert_eq!(
        renewal.duration_since(validity.not_before).unwrap(),
        life * 2 / 3
    );
}

#[test]
fn a_certificate_with_no_role_is_not_made() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let key = SecretKey::generate(&env).unwrap();
    let validity = Validity::from_now(env.now(), urd_ca::NODE_LIFETIME);
    assert!(
        authority
            .issue(&env, node(1), Roles::NONE, &key.public(), validity)
            .is_err()
    );
}

#[test]
fn a_public_key_off_the_curve_is_refused() {
    assert!(urd_ca::PublicKey::from_bytes(&[0; 31]).is_err(), "31 bytes");
    // The identity point, of small order: no one's key.
    let mut identity = [0; 32];
    identity[0] = 1;
    assert!(urd_ca::PublicKey::from_bytes(&identity).is_err());
    let env = RealEnv::new();
    let key = SecretKey::generate(&env).unwrap();
    let bytes = key.public().to_bytes();
    assert_eq!(urd_ca::PublicKey::from_bytes(&bytes).unwrap(), key.public());
}

#[test]
fn a_key_reads_back_from_its_pem() {
    let env = RealEnv::new();
    let key = SecretKey::generate(&env).unwrap();
    let read = SecretKey::from_pem(key.to_pem().as_bytes()).unwrap();
    assert_eq!(read.public(), key.public());
    assert!(key.to_pem().starts_with("-----BEGIN PRIVATE KEY-----\n"));
    assert!(
        SecretKey::from_pem(b"-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n")
            .is_err()
    );
}
