//! Placement: distinct failure domains, shares in proportion to capacity, and a new node
//! taking only the keys it now owns.

use std::collections::{BTreeMap, BTreeSet};

use urd_replica::{Key, Map, Member, NodeId, Placement, RepoKey};
use urd_types::Hash;

fn node(n: u64) -> NodeId {
    NodeId::new(n).unwrap()
}

fn repo() -> RepoKey {
    RepoKey::from_bytes([7; 16])
}

/// Key number `n`: an object's id.
fn key(n: u64) -> Hash {
    Hash::from_bytes(*blake3::hash(&n.to_le_bytes()).as_bytes())
}

/// The map of `members`, as (number, capacity, domain).
fn map(members: &[(u64, u64, &str)]) -> Map {
    let members = members
        .iter()
        .map(|&(n, capacity, domain)| Member::store(node(n), capacity, domain))
        .collect();
    Map::new(1, members).unwrap()
}

#[test]
fn owners_are_in_distinct_failure_domains_while_there_are_enough() {
    let rich = Placement::new(&map(&[
        (1, 1, "a"),
        (2, 1, "a"),
        (3, 1, "b"),
        (4, 1, "b"),
        (5, 1, "c"),
        (6, 1, "c"),
    ]));
    let domain = |n: NodeId| ["a", "a", "b", "b", "c", "c"][usize::try_from(n.get() - 1).unwrap()];
    for n in 0..2_000 {
        let placed = rich.place(&repo(), Key::Object(key(n)), 3, 2);
        let domains: BTreeSet<&str> = placed.owners.iter().map(|&o| domain(o)).collect();
        assert_eq!(domains.len(), 3, "key {n}: {placed:?}");
        assert_eq!(placed.fallbacks.len(), 2);
        assert!(placed.fallbacks.iter().all(|f| !placed.owners.contains(f)));
    }

    // Two domains for three owners: both domains, and three distinct nodes.
    let poor = Placement::new(&map(&[(1, 1, "a"), (2, 1, "a"), (3, 1, "b"), (4, 1, "b")]));
    let domain = |n: NodeId| if n.get() <= 2 { "a" } else { "b" };
    for n in 0..2_000u64 {
        let placed = poor.place(&repo(), Key::Record(&n.to_le_bytes()), 3, 2);
        let nodes: BTreeSet<NodeId> = placed.owners.iter().copied().collect();
        let domains: BTreeSet<&str> = placed.owners.iter().map(|&o| domain(o)).collect();
        assert_eq!(nodes.len(), 3, "key {n}: {placed:?}");
        assert_eq!(domains.len(), 2, "key {n}: {placed:?}");
        assert_eq!(placed.fallbacks.len(), 1);
    }
}

#[test]
fn each_node_is_first_for_its_share_of_the_capacity() {
    let capacities = [(1, 1), (2, 2), (3, 3), (4, 4)];
    let members: Vec<(u64, u64, &str)> = capacities
        .iter()
        .map(|&(n, capacity)| {
            (
                n,
                capacity,
                ["a", "b", "c", "d"][usize::try_from(n - 1).unwrap()],
            )
        })
        .collect();
    let placement = Placement::new(&map(&members));
    let keys = 40_000u64;
    let mut first: BTreeMap<NodeId, u64> = BTreeMap::new();
    for n in 0..keys {
        let order = placement.order(&repo(), Key::Object(key(n)));
        *first.entry(order[0]).or_default() += 1;
    }
    let total: u64 = capacities.iter().map(|&(_, c)| c).sum();
    for (n, capacity) in capacities {
        #[allow(clippy::cast_precision_loss, reason = "counts of a test")]
        let (share, expected) = (
            first[&node(n)] as f64 / keys as f64,
            capacity as f64 / total as f64,
        );
        assert!(
            (share - expected).abs() <= 0.1 * expected,
            "node {n}: first for {share:.4} of the keys, expected {expected:.4}: {first:?}"
        );
    }
}

#[test]
fn a_node_added_takes_only_the_keys_it_now_owns() {
    let before = Placement::new(&map(&[
        (1, 1, "a"),
        (2, 1, "b"),
        (3, 1, "c"),
        (4, 1, "a"),
        (5, 1, "b"),
    ]));
    let after = Placement::new(&map(&[
        (1, 1, "a"),
        (2, 1, "b"),
        (3, 1, "c"),
        (4, 1, "a"),
        (5, 1, "b"),
        (6, 1, "c"),
    ]));
    let keys = 10_000u64;
    let mut moved = 0u64;
    for n in 0..keys {
        let old: BTreeSet<NodeId> = before
            .place(&repo(), Key::Object(key(n)), 3, 0)
            .owners
            .into_iter()
            .collect();
        let new: BTreeSet<NodeId> = after
            .place(&repo(), Key::Object(key(n)), 3, 0)
            .owners
            .into_iter()
            .collect();
        let gained: Vec<&NodeId> = new.difference(&old).collect();
        assert!(
            gained.is_empty() || gained == [&node(6)],
            "key {n}: {old:?} became {new:?}"
        );
        assert!(
            old.difference(&new).count() <= 1,
            "key {n}: {old:?} became {new:?}"
        );
        if !gained.is_empty() {
            moved += 1;
        }
    }
    // The new node owns about 3 of the 6 nodes' shares: half the keys, within a tenth.
    #[allow(clippy::cast_precision_loss, reason = "counts of a test")]
    let share = moved as f64 / keys as f64;
    assert!((0.4..=0.6).contains(&share), "{moved} of {keys} keys moved");
}

#[test]
fn every_reader_finds_the_same_owners_whatever_the_order_of_the_map() {
    let members = [
        (1, 3, "a"),
        (2, 1, "b"),
        (3, 2, "c"),
        (4, 5, "a"),
        (5, 1, "b"),
    ];
    let mut reversed = members;
    reversed.reverse();
    let (one, other) = (
        Placement::new(&map(&members)),
        Placement::new(&map(&reversed)),
    );
    for n in 0..2_000 {
        let k = n.to_string();
        assert_eq!(
            one.place(&repo(), Key::Record(k.as_bytes()), 3, 2),
            other.place(&repo(), Key::Record(k.as_bytes()), 3, 2),
            "key {n}"
        );
    }
    // And a record's key and an object's id with the same bytes live apart.
    let id = key(1);
    let differ = (0..64).any(|n| {
        let id = key(n);
        one.order(&repo(), Key::Object(id)) != one.order(&repo(), Key::Record(id.as_bytes()))
    });
    assert!(differ, "{id:?}");
}

#[test]
fn a_map_file_reads_back() {
    let text = r#"
        epoch = 7

        [[node]]
        id = "0000000000000001"
        capacity = 3
        domain = "rack-a"

        [[node]]
        id = "00000000000000ff"
        roles = ["api", "store"]

        [[node]]
        id = "0000000000000002"
        roles = ["api"]
    "#;
    let map = Map::from_toml(text).unwrap();
    assert_eq!(map.epoch, 7);
    let stores: Vec<(NodeId, u64, &str)> = map
        .stores()
        .map(|m| (m.node, m.capacity, m.domain.as_str()))
        .collect();
    assert_eq!(
        stores,
        [(node(1), 3, "rack-a"), (node(255), 1, "00000000000000ff")]
    );
    for wrong in [
        "epoch = 1\n[[node]]\nid = \"1\"",
        "epoch = 1\n[[node]]\nid = \"0000000000000000\"",
        "epoch = 1\n[[node]]\nid = \"0000000000000001\"\nroles = [\"boss\"]",
        "epoch = 1\n[[node]]\nid = \"0000000000000001\"\n[[node]]\nid = \"0000000000000001\"",
        "[[node]]\nid = \"0000000000000001\"",
        "epoch = 1\nextra = 2",
    ] {
        assert!(Map::from_toml(wrong).is_err(), "{wrong}");
    }
}
