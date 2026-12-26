//! Specification of `urd_types::shard`: the rule that cuts a large map into nodes, and the
//! identities of the objects it makes.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use urd_types::id::{FileChangeListId, TreeShardId};
use urd_types::object::ObjectType;
use urd_types::path::{MAX_NAME_LEN, MAX_PATH_LEN};
use urd_types::shard::{
    self, BOUNDARY_CONTEXT, Cutter, ENTRY_ESTIMATE, LIMIT, MapKind, ShardError,
};
use urd_types::{Domain, Hash};

/// The boundary hash computed from its definition, with BLAKE3 called directly.
fn reference_hash(level: u8, key: &[u8]) -> u64 {
    let mut input = vec![level];
    input.extend_from_slice(key);
    let out = blake3::derive_key("urd v1 shard boundary", &input);
    u64::from_le_bytes(out[..8].try_into().unwrap())
}

/// Whether `key` passes the hash test of a natural cut at `level`, in a map of `kind`.
fn passes(kind: MapKind, level: u8, key: &[u8]) -> bool {
    shard::boundary_hash(level, key) < kind.threshold(key.len()).unwrap()
}

/// The first key `<prefix><counter>` that passes the hash test of `kind` at `level`, or that
/// fails it.
fn find_key(kind: MapKind, prefix: &str, level: u8, passing: bool) -> Vec<u8> {
    (0u32..1_000_000)
        .map(|i| format!("{prefix}{i}").into_bytes())
        .find(|key| passes(kind, level, key) == passing)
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
fn the_boundary_hash_is_its_definition_for_keys_of_every_length() {
    // Keys up to the longest path, around the 63 bytes that fit with the level in one block.
    let lengths = (0..=200).chain([255, 256, 1_023, 1_024, 1_025, 2_008, MAX_PATH_LEN]);
    for len in lengths {
        let key: Vec<u8> = (0..len)
            .map(|i| b'a' + u8::try_from(i % 26).unwrap())
            .collect();
        for level in [0, 1, 2, 7, 255] {
            assert_eq!(
                shard::boundary_hash(level, &key),
                reference_hash(level, &key),
                "level {level}, a key of {len} bytes"
            );
        }
    }
}

#[test]
fn the_constants_are_frozen() {
    assert_eq!(LIMIT, 65_472);
    assert_eq!(ENTRY_ESTIMATE, 40);
    assert_eq!(BOUNDARY_CONTEXT, "urd v1 shard boundary");
    // With the envelope and the heads of the map and the list, a node of `LIMIT` bytes of
    // items stays under 64 KiB.
    const { assert!(LIMIT + 64 <= 65_536) };

    // Trees are cut small: flat up to 2 KiB, natural cuts about every 2 KiB past 512 bytes.
    let tree = MapKind::Tree;
    assert_eq!(tree.flat_limit(), 2_048);
    assert_eq!(tree.target(), 2_048);
    assert_eq!(tree.minimum(), 512);
    assert_eq!(tree.threshold_unit(), 9_007_199_254_740_991);
    assert_eq!(tree.threshold_unit(), u64::MAX / 2_048);
    assert_eq!(tree.max_key_len(), 2_008);
    assert_eq!(tree.largest_item(), 340);

    // Lists of file changes keep the constants they always had.
    let changes = MapKind::FileChanges;
    assert_eq!(changes.flat_limit(), LIMIT);
    assert_eq!(changes.target(), 8_192);
    assert_eq!(changes.minimum(), 2_048);
    assert_eq!(changes.threshold_unit(), 2_251_799_813_685_247);
    assert_eq!(changes.threshold_unit(), u64::MAX / 8_192);
    assert_eq!(changes.max_key_len(), MAX_PATH_LEN);
    assert_eq!(changes.largest_item(), 8_320);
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
    let tree = MapKind::Tree;
    let unit = tree.threshold_unit();
    assert_eq!(tree.threshold(0), Some(unit * 40));
    assert_eq!(tree.threshold(1), Some(unit * 41));
    assert_eq!(
        tree.threshold(MAX_NAME_LEN),
        Some(unit * (255 + 40)),
        "the longest name"
    );
    // The longest key's threshold is the largest under 2⁶⁴; one byte more would not fit.
    assert_eq!(tree.threshold(2_008), Some(unit * 2_048));
    assert_eq!(unit.checked_mul(2_049), None);
    assert_eq!(tree.threshold(2_009), None);

    let changes = MapKind::FileChanges;
    let unit = changes.threshold_unit();
    assert_eq!(changes.threshold(0), Some(unit * 40));
    assert_eq!(changes.threshold(1), Some(unit * 41));
    assert_eq!(changes.threshold(MAX_PATH_LEN), Some(unit * (4_096 + 40)));
    // Longer keys are not keys of any map.
    assert_eq!(changes.threshold(MAX_PATH_LEN + 1), None);
}

#[test]
fn a_natural_cut_needs_the_minimum() {
    // Fills of the kind's minimum less 100 bytes, in items no larger than its largest one.
    for (kind, fill) in [
        (MapKind::Tree, &[300, 112][..]),
        (
            MapKind::FileChanges,
            &[300, 300, 300, 300, 300, 300, 148][..],
        ),
    ] {
        let minimum = kind.minimum();
        assert_eq!(fill.iter().sum::<usize>(), minimum - 100);
        let pass = find_key(kind, "p", 0, true);
        let fail = find_key(kind, "f", 0, false);

        // The passing key brings the node to one byte under the minimum: no cut.
        let mut cutter = Cutter::new(kind, 0);
        let pushes = push_all(&mut cutter, &fail, fill);
        assert!(pushes.iter().all(|&cut| !cut));
        assert!(
            !cutter.push(&pass, 99).unwrap(),
            "{kind:?}: one byte under the minimum"
        );
        assert_eq!(cutter.size(), minimum - 1);

        // The same, to exactly the minimum: the node ends there.
        let mut cutter = Cutter::new(kind, 0);
        push_all(&mut cutter, &fail, fill);
        assert!(cutter.push(&pass, 100).unwrap(), "{kind:?}: the minimum");
        assert_eq!((cutter.size(), cutter.count()), (0, 0), "a new node starts");

        // Past the minimum, a key that fails the hash test does not end the node.
        let mut cutter = Cutter::new(kind, 0);
        let pushes = push_all(&mut cutter, &fail, &[300; 20]);
        assert!(pushes.iter().all(|&cut| !cut));
        assert_eq!(cutter.size(), 6_000);
    }
}

#[test]
fn the_hash_test_is_the_one_of_the_kind() {
    // A key that passes the test of trees but not the one of file changes, whose target is
    // four times larger: past the minimum, it ends a node of a tree, never one of file
    // changes.
    let key = (0u32..1_000_000)
        .map(|i| format!("k{i}").into_bytes())
        .find(|key| passes(MapKind::Tree, 0, key) && !passes(MapKind::FileChanges, 0, key))
        .unwrap();
    let mut tree = Cutter::new(MapKind::Tree, 0);
    assert_eq!(push_all(&mut tree, &key, &[300, 300]), [false, true]);
    let mut changes = Cutter::new(MapKind::FileChanges, 0);
    let pushes = push_all(&mut changes, &key, &[300; 20]);
    assert!(pushes.iter().all(|&cut| !cut));
    assert_eq!(changes.size(), 6_000);
}

#[test]
fn a_cut_is_forced_past_the_limit_minus_the_largest_item() {
    for kind in [MapKind::Tree, MapKind::FileChanges] {
        let fail = find_key(kind, "f", 0, false);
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
    let kind = MapKind::FileChanges;
    let pass = find_key(kind, "p", 1, true);
    let mut cutter = Cutter::new(kind, 1);
    assert!(
        !cutter.push(&pass, 3_000).unwrap(),
        "one item is not enough"
    );
    assert!(cutter.push(&pass, 10).unwrap(), "two are");
    assert_eq!(cutter.level(), 1);

    // At level 0, one item is enough.
    let pass = find_key(kind, "p", 0, true);
    let mut cutter = Cutter::new(kind, 0);
    assert!(cutter.push(&pass, 3_000).unwrap());
}

#[test]
fn the_hash_test_is_the_one_of_the_cutter_level() {
    // A key that passes at level 1 but not at level 0 cuts only at level 1: two items of 300
    // bytes pass the minimum of trees.
    let tree = MapKind::Tree;
    let key = (0u32..1_000_000)
        .map(|i| format!("k{i}").into_bytes())
        .find(|key| passes(tree, 1, key) && !passes(tree, 0, key))
        .unwrap();
    for (level, cuts) in [(0, false), (1, true)] {
        let mut cutter = Cutter::new(tree, level);
        let pushes = push_all(&mut cutter, &key, &[300; 2]);
        assert!(!pushes[0], "under the minimum");
        assert_eq!(pushes[1], cuts, "level {level}");
    }
}

#[test]
fn the_cutter_can_start_again() {
    let fail = find_key(MapKind::Tree, "f", 0, false);
    let mut cutter = Cutter::new(MapKind::Tree, 0);
    push_all(&mut cutter, &fail, &[100, 100]);
    assert_eq!((cutter.size(), cutter.count()), (200, 2));
    cutter.restart();
    assert_eq!((cutter.size(), cutter.count()), (0, 0));
    assert_eq!(cutter, Cutter::new(MapKind::Tree, 0));
}

#[test]
fn the_cutter_refuses_items_the_rule_does_not_bound() {
    for (kind, largest, longest) in [
        (MapKind::Tree, 340, 2_008),
        (MapKind::FileChanges, 8_320, 4_096),
    ] {
        let mut cutter = Cutter::new(kind, 0);
        assert_eq!(
            cutter.push(b"a", largest + 1),
            Err(ShardError::ItemTooLarge { size: largest + 1 })
        );
        let long = vec![b'a'; longest + 1];
        assert_eq!(
            cutter.push(&long, 10),
            Err(ShardError::KeyTooLong { len: longest + 1 })
        );
        // Neither counted.
        assert_eq!((cutter.size(), cutter.count()), (0, 0));
        assert_eq!(cutter.push(&long[..longest], largest), Ok(false));
    }
}

#[test]
fn the_errors_of_the_rule_say_what_is_wrong() {
    let cases = [
        (
            ShardError::Level(256),
            "level 256 is written, but must be 1 to 255",
        ),
        (
            ShardError::PointerAtLevelZero,
            "a pointer at level 0, where items are entries",
        ),
        (
            ShardError::EntryAboveLevelZero,
            "an entry above level 0, where items are pointers",
        ),
        (ShardError::ZeroCount, "a pointer that counts no entry"),
        (ShardError::Empty, "a node with no item"),
        (
            ShardError::TooFewPointers,
            "the root of a sharded tree has one pointer or none",
        ),
        (
            ShardError::TooLarge { size: 65_473 },
            "items of 65473 bytes in all, more than 65472: a map this large is sharded",
        ),
        (
            ShardError::TooSmall { size: 2_048 },
            "a sharded root over entries of 2048 bytes in all, within the flat limit: a map \
             this small is flat",
        ),
        (
            ShardError::EarlyCut { index: 3 },
            "the cut rule ends the node at item 3, before its last",
        ),
        (
            ShardError::ItemTooLarge { size: 341 },
            "an item of 341 bytes, larger than any item of its map",
        ),
        (
            ShardError::KeyTooLong { len: 2_009 },
            "a key of 2009 bytes, longer than any key of its map",
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
    }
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
