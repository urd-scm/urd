//! Specification of `urd_types::shard`: the rule that cuts a large map into nodes, and the
//! identities of the objects it makes.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use urd_types::id::{FileChangeListId, TreeShardId};
use urd_types::object::ObjectType;
use urd_types::path::MAX_PATH_LEN;
use urd_types::shard::{
    self, BOUNDARY_CONTEXT, Cutter, ENTRY_ESTIMATE, LIMIT, MINIMUM, MapKind, ShardError, TARGET,
    THRESHOLD_UNIT,
};
use urd_types::{Domain, Hash};

/// The boundary hash computed from its definition, with BLAKE3 called directly.
fn reference_hash(level: u8, key: &[u8]) -> u64 {
    let mut input = vec![level];
    input.extend_from_slice(key);
    let out = blake3::derive_key("urd v1 shard boundary", &input);
    u64::from_le_bytes(out[..8].try_into().unwrap())
}

/// Whether `key` passes the hash test of a natural cut at `level`.
fn passes(level: u8, key: &[u8]) -> bool {
    shard::boundary_hash(level, key) < shard::threshold(key.len()).unwrap()
}

/// The first key `<prefix><counter>` that passes the hash test at `level`, or that fails it.
fn find_key(prefix: &str, level: u8, passing: bool) -> Vec<u8> {
    (0u32..1_000_000)
        .map(|i| format!("{prefix}{i}").into_bytes())
        .find(|key| passes(level, key) == passing)
        .unwrap()
}

/// Pushes `sizes` with `key`, and returns whether each push ended the node.
fn push_all(cutter: &mut Cutter, key: &[u8], sizes: &[usize]) -> Vec<bool> {
    sizes
        .iter()
        .map(|&size| cutter.push(key, size).unwrap())
        .collect()
}

#[test]
fn the_constants_are_frozen() {
    assert_eq!(LIMIT, 65_472);
    assert_eq!(MINIMUM, 2_048);
    assert_eq!(TARGET, 8_192);
    assert_eq!(ENTRY_ESTIMATE, 40);
    assert_eq!(THRESHOLD_UNIT, 2_251_799_813_685_247);
    assert_eq!(THRESHOLD_UNIT, u64::MAX / 8_192);
    assert_eq!(MapKind::Tree.largest_item(), 340);
    assert_eq!(MapKind::FileChanges.largest_item(), 8_320);
    assert_eq!(BOUNDARY_CONTEXT, "urd v1 shard boundary");
    // With the envelope and the heads of the map and the list, a node of `LIMIT` bytes of
    // items stays under 64 KiB.
    const { assert!(LIMIT + 64 <= 65_536) };
}

#[test]
fn the_boundary_hash_is_frozen() {
    // Frozen values: if one changes, every sharded map changes its layout and its id.
    let golden: [(u8, &[u8], u64); 6] = [
        (0, b"", 0x611e_49b9_2395_38f7),
        (0, b"a", 0x34dc_d4f9_962c_68fd),
        (1, b"a", 0x4c56_aaae_6385_b75b),
        (2, b"a", 0x207b_8c6b_5b44_cc14),
        (0, b"src/main.rs", 0xd58a_e73b_06ae_1290),
        (255, b"Cargo.toml", 0x6d13_961d_958e_da12),
    ];
    for (level, key, expected) in golden {
        let key_text = String::from_utf8_lossy(key);
        assert_eq!(
            reference_hash(level, key),
            expected,
            "reference, level {level}, key {key_text:?}"
        );
        assert_eq!(
            shard::boundary_hash(level, key),
            expected,
            "level {level}, key {key_text:?}"
        );
    }
}

#[test]
fn the_level_is_part_of_the_hash() {
    for key in [&b"a"[..], b"b", b"src"] {
        assert_ne!(shard::boundary_hash(0, key), shard::boundary_hash(1, key));
        assert_ne!(shard::boundary_hash(1, key), shard::boundary_hash(2, key));
    }
}

#[test]
fn the_threshold_grows_with_the_key() {
    assert_eq!(shard::threshold(0), Some(THRESHOLD_UNIT * 40));
    assert_eq!(shard::threshold(1), Some(THRESHOLD_UNIT * 41));
    assert_eq!(
        shard::threshold(MAX_PATH_LEN),
        Some(THRESHOLD_UNIT * (4_096 + 40))
    );
    // Longer keys are not keys of any map, and would bring the product near overflow.
    assert_eq!(shard::threshold(MAX_PATH_LEN + 1), None);
}

#[test]
fn a_natural_cut_needs_the_minimum() {
    let pass = find_key("p", 0, true);
    let fail = find_key("f", 0, false);

    // 6 × 300 + 148 = 1,948 bytes, then the passing key brings the node to 2,047: no cut.
    let mut cutter = Cutter::new(MapKind::Tree, 0);
    let fill = push_all(&mut cutter, &fail, &[300, 300, 300, 300, 300, 300, 148]);
    assert!(fill.iter().all(|&cut| !cut));
    assert_eq!(cutter.size(), 1_948);
    assert!(
        !cutter.push(&pass, 99).unwrap(),
        "2,047 bytes is under the minimum"
    );
    assert_eq!(cutter.size(), 2_047);

    // The same, to exactly 2,048: the node ends there.
    let mut cutter = Cutter::new(MapKind::Tree, 0);
    push_all(&mut cutter, &fail, &[300, 300, 300, 300, 300, 300, 148]);
    assert!(
        cutter.push(&pass, 100).unwrap(),
        "2,048 bytes is the minimum"
    );
    assert_eq!((cutter.size(), cutter.count()), (0, 0), "a new node starts");

    // Past the minimum, a key that fails the hash test does not end the node.
    let mut cutter = Cutter::new(MapKind::Tree, 0);
    let pushes = push_all(&mut cutter, &fail, &[300; 20]);
    assert!(pushes.iter().all(|&cut| !cut));
    assert_eq!(cutter.size(), 6_000);
}

#[test]
fn a_cut_is_forced_past_the_limit_minus_the_largest_item() {
    for kind in [MapKind::Tree, MapKind::FileChanges] {
        let fail = find_key("f", 0, false);
        let largest = kind.largest_item();
        let bound = LIMIT - largest;
        let mut cutter = Cutter::new(kind, 0);
        // Exactly `bound` bytes: not past it.
        let mut sizes = vec![largest; bound / largest];
        sizes.push(bound % largest);
        let pushes = push_all(&mut cutter, &fail, &sizes);
        assert!(pushes.iter().all(|&cut| !cut), "{kind:?}");
        assert_eq!(cutter.size(), bound);
        // One more byte ends the node, whatever the key.
        assert!(cutter.push(&fail, 1).unwrap(), "{kind:?}");
        assert_eq!(cutter.size(), 0);
    }
}

#[test]
fn above_level_zero_a_natural_cut_needs_two_items() {
    // A pointer to file changes can pass the minimum alone: its first path can be long.
    let pass = find_key("p", 1, true);
    let mut cutter = Cutter::new(MapKind::FileChanges, 1);
    assert!(
        !cutter.push(&pass, 3_000).unwrap(),
        "one item is not enough"
    );
    assert!(cutter.push(&pass, 10).unwrap(), "two are");
    assert_eq!(cutter.level(), 1);

    // At level 0, one item is enough.
    let pass = find_key("p", 0, true);
    let mut cutter = Cutter::new(MapKind::FileChanges, 0);
    assert!(cutter.push(&pass, 3_000).unwrap());
}

#[test]
fn the_hash_test_is_the_one_of_the_cutter_level() {
    // A key that passes at level 1 but not at level 0 cuts only at level 1.
    let key = (0u32..1_000_000)
        .map(|i| format!("k{i}").into_bytes())
        .find(|key| passes(1, key) && !passes(0, key))
        .unwrap();
    for (level, cuts) in [(0, false), (1, true)] {
        let mut cutter = Cutter::new(MapKind::Tree, level);
        let pushes = push_all(&mut cutter, &key, &[300; 7]);
        assert!(pushes[..6].iter().all(|&cut| !cut));
        assert_eq!(pushes[6], cuts, "level {level}");
    }
}

#[test]
fn the_cutter_can_start_again() {
    let fail = find_key("f", 0, false);
    let mut cutter = Cutter::new(MapKind::Tree, 0);
    push_all(&mut cutter, &fail, &[100, 100]);
    assert_eq!((cutter.size(), cutter.count()), (200, 2));
    cutter.restart();
    assert_eq!((cutter.size(), cutter.count()), (0, 0));
    assert_eq!(cutter, Cutter::new(MapKind::Tree, 0));
}

#[test]
fn the_cutter_refuses_items_the_rule_does_not_bound() {
    let mut cutter = Cutter::new(MapKind::Tree, 0);
    assert_eq!(
        cutter.push(b"a", 341),
        Err(ShardError::ItemTooLarge { size: 341 })
    );
    let long = vec![b'a'; MAX_PATH_LEN + 1];
    assert_eq!(
        cutter.push(&long, 10),
        Err(ShardError::KeyTooLong { len: 4_097 })
    );
    // Neither counted.
    assert_eq!((cutter.size(), cutter.count()), (0, 0));
    assert_eq!(cutter.push(&long[..MAX_PATH_LEN], 340), Ok(false));
}

// The objects of sharded maps.

#[test]
fn shards_and_file_change_lists_have_their_own_tags_and_domains() {
    for (ty, tag, domain) in [
        (ObjectType::TreeShard, 0x21, Domain::TreeShard),
        (ObjectType::FileChangeList, 0x11, Domain::FileChangeList),
    ] {
        assert_eq!(ty.tag(), tag);
        assert_eq!(ObjectType::from_tag(tag), Some(ty));
        assert_eq!(ty.domain(), domain);
        assert!(ty.has_envelope());
        assert_eq!(ty.hash(b"bytes"), Hash::of(domain, b"bytes"));
    }
    assert_eq!(Domain::TreeShard.context(), Some("urd v1 tree shard"));
    assert_eq!(
        Domain::FileChangeList.context(),
        Some("urd v1 file changes")
    );
}

#[test]
fn the_new_domains_are_frozen() {
    let golden = [
        (
            Domain::TreeShard,
            &b""[..],
            "7f44373e21e1b4a178e49dbfd6704b496070a6b7a91d8679c74c207e749a2ba4",
        ),
        (
            Domain::TreeShard,
            b"abc",
            "7a3bcf09f60e1fc47daee536817b5cc9317f9897096d6910c949321b3302d397",
        ),
        (
            Domain::FileChangeList,
            b"",
            "8124e2b0003ff6521c6b5fbef0bcea9a0c9cec733b7dbd61fb4b1e67aaec03e8",
        ),
        (
            Domain::FileChangeList,
            b"abc",
            "10dfa18576cd62bf4b3080569b44e476d7807fa262bc061affab1c65742e1893",
        ),
    ];
    for (domain, input, hex) in golden {
        let key = blake3::derive_key(domain.context().unwrap(), input);
        assert_eq!(Hash::of(domain, input), Hash::from_bytes(key));
        assert_eq!(
            Hash::of(domain, input).to_string(),
            hex,
            "{domain:?} of {input:?}"
        );
    }
}

#[test]
fn the_new_domains_never_collide_with_the_others() {
    let all = [
        Domain::Content,
        Domain::Chunk,
        Domain::Changeset,
        Domain::Tree,
        Domain::Patch,
        Domain::TreeShard,
        Domain::FileChangeList,
    ];
    for (i, a) in all.iter().enumerate() {
        for b in &all[i + 1..] {
            assert_ne!(Hash::of(*a, b"abc"), Hash::of(*b, b"abc"), "{a:?} vs {b:?}");
        }
    }
}

#[test]
fn shard_ids_hash_in_their_domains_and_name_their_kind() {
    let bytes = b"a node";
    assert_eq!(
        TreeShardId::of(bytes).hash(),
        Hash::of(Domain::TreeShard, bytes)
    );
    assert_eq!(
        FileChangeListId::of(bytes).hash(),
        Hash::of(Domain::FileChangeList, bytes)
    );
    let shard = TreeShardId::of(bytes);
    assert_eq!(format!("{shard:?}"), format!("TreeShardId({shard})"));
    let list = FileChangeListId::of(bytes);
    assert_eq!(format!("{list:?}"), format!("FileChangeListId({list})"));
}
