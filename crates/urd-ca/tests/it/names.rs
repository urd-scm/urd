//! What a certificate names: nodes, roles, and the strict reading of a certificate's names.

use rcgen::{CertificateParams, KeyPair, SanType};
use rustls::pki_types::CertificateDer;
use urd_ca::{NodeId, NotANode, Peer, Role, Roles, Serial};

#[test]
fn a_node_reads_as_hexadecimal_and_shows_its_16_digits() {
    let node: NodeId = "1a2b".parse().unwrap();
    assert_eq!(node.get(), 0x1a2b);
    assert_eq!(node.to_string(), "0000000000001a2b");
    assert!("0".parse::<NodeId>().is_err(), "zero numbers no node");
    assert!("".parse::<NodeId>().is_err());
    assert!("12345678901234567".parse::<NodeId>().is_err(), "17 digits");
    assert!("+1".parse::<NodeId>().is_err());
    assert!("xyz".parse::<NodeId>().is_err());
}

#[test]
fn roles_read_as_a_list_and_show_in_their_order() {
    let roles: Roles = "store,meta".parse().unwrap();
    assert!(roles.contains(Role::Meta) && roles.contains(Role::Store));
    assert!(!roles.contains(Role::Api));
    assert_eq!(roles.to_string(), "store,meta");
    assert_eq!(Roles::all().to_string(), "api,store,meta,cache,derive");
    assert!("meta,meta".parse::<Roles>().is_err(), "a role twice");
    assert!("meta,".parse::<Roles>().is_err(), "an empty name");
    assert!("admin".parse::<Roles>().is_err(), "a role no one knows");
    assert!(Roles::all().covers(roles));
    assert!(!roles.covers(Roles::all()));
    assert!(roles.covers(Roles::NONE));
}

#[test]
fn a_serial_reads_as_hexadecimal() {
    let serial: Serial = "01ff".parse().unwrap();
    assert_eq!(serial.as_bytes(), &[1, 0xff]);
    assert_eq!(serial.to_string(), "01ff");
    assert!("1ff".parse::<Serial>().is_err(), "an odd number of digits");
    assert!("".parse::<Serial>().is_err());
    assert!("zz".parse::<Serial>().is_err());
    assert!("00".repeat(21).parse::<Serial>().is_err(), "21 bytes");
}

/// A certificate, signed by no authority, whose names are `names`.
fn named(names: &[SanType]) -> CertificateDer<'static> {
    let mut params = CertificateParams::default();
    params.subject_alt_names = names.to_vec();
    let key = KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    params.self_signed(&key).unwrap().der().clone()
}

fn uri(text: &str) -> SanType {
    SanType::URI(text.try_into().unwrap())
}

fn peer_of(names: &[SanType]) -> Result<Peer, NotANode> {
    let cert = named(names);
    let parsed = webpki::EndEntityCert::try_from(&cert).unwrap();
    Peer::from_cert(&parsed)
}

#[test]
fn a_certificate_names_a_node_and_its_roles() {
    let peer = peer_of(&[
        uri("urd://node/00000000000000ab"),
        uri("urd://role/meta"),
        uri("urd://role/store"),
    ])
    .unwrap();
    assert_eq!(peer.node.get(), 0xab);
    assert_eq!(peer.roles.to_string(), "store,meta");
}

#[test]
fn a_certificate_named_otherwise_names_no_node() {
    let node = uri("urd://node/00000000000000ab");
    let meta = uri("urd://role/meta");
    let cases: Vec<(&str, Vec<SanType>)> = vec![
        ("no node", vec![meta.clone()]),
        ("no role", vec![node.clone()]),
        (
            "two nodes",
            vec![
                node.clone(),
                uri("urd://node/00000000000000ac"),
                meta.clone(),
            ],
        ),
        ("a short number", vec![uri("urd://node/ab"), meta.clone()]),
        (
            "a number in capitals",
            vec![uri("urd://node/00000000000000AB"), meta.clone()],
        ),
        (
            "node zero",
            vec![uri("urd://node/0000000000000000"), meta.clone()],
        ),
        (
            "a role twice",
            vec![node.clone(), meta.clone(), meta.clone()],
        ),
        (
            "an unknown role",
            vec![node.clone(), uri("urd://role/admin")],
        ),
        (
            "an unknown name of the cluster",
            vec![node.clone(), meta.clone(), uri("urd://user/ada")],
        ),
        (
            "a name outside the cluster",
            vec![node.clone(), meta.clone(), uri("https://example.com/")],
        ),
        (
            "a DNS name",
            vec![
                node.clone(),
                meta.clone(),
                SanType::DnsName("node.example.com".try_into().unwrap()),
            ],
        ),
    ];
    for (case, names) in cases {
        assert!(peer_of(&names).is_err(), "{case}: taken");
    }
}
