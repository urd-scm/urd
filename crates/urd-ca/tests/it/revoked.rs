//! The revoked list: serials of certificates, and nodes removed, whatever serial they show;
//! its copy in memory, which says when it changes.

use urd_ca::{Peer, Revocations, Revoked, Roles, Serial};

use crate::{node, run};

fn peer(n: u64, serial: &str) -> Peer {
    Peer {
        node: node(n),
        roles: Roles::all(),
        serial: serial.parse::<Serial>().unwrap(),
    }
}

#[test]
fn a_list_names_serials_and_removed_nodes() {
    let text = "# a comment\n\
                0102  # a certificate\n\
                node 00000000000000ab  # removed\n\
                \n";
    let list = Revoked::parse(text).unwrap();
    assert!(list.contains(&"0102".parse().unwrap()));
    assert!(list.contains_node(node(0xab)));
    assert!(!list.contains_node(node(0xac)));
    assert_eq!(list.len(), 1, "one serial");
    assert_eq!(list.nodes().copied().collect::<Vec<_>>(), vec![node(0xab)]);
    // Refused: its serial, or any certificate of a removed node.
    assert!(list.refuses(&peer(7, "0102")));
    assert!(list.refuses(&peer(0xab, "0f0f")));
    assert!(!list.refuses(&peer(7, "0f0f")));
    for wrong in [
        "node ab",
        "node",
        "node 00000000000000ab extra",
        "nodes 0102",
    ] {
        assert!(Revoked::parse(wrong).is_err(), "{wrong:?}");
    }
}

#[test]
fn a_node_added_to_a_list_is_refused() {
    let mut list = Revoked::none();
    assert!(list.insert_node(node(3)));
    assert!(!list.insert_node(node(3)), "once");
    assert!(list.refuses(&peer(3, "01")));
    let shared = Revocations::default();
    assert!(!shared.refuses(&peer(3, "01")));
    shared.replace(list);
    assert!(shared.refuses(&peer(3, "01")));
}

#[test]
fn the_list_in_memory_says_when_it_changes() {
    let shared = Revocations::default();
    run(async {
        let changed = shared.changed();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let mut list = Revoked::none();
        list.insert_node(node(5));
        shared.replace(list);
        tokio::time::timeout(std::time::Duration::from_secs(5), changed)
            .await
            .expect("told of the change");
    });
}
