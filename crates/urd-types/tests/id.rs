//! Specification of `urd_types::id`.

use std::collections::BTreeSet;
use std::fmt::{Debug, Display};
use std::str::FromStr;

use urd_types::hash::ParseHashError;
use urd_types::id::{
    ChangeId, ChangesetId, ChunkId, ContentId, Id, Kind, ParseChangeIdError, PatchId, TreeId,
    TreeKind,
};
use urd_types::{Domain, Hash};

/// Everything an identifier must be, checked at compile time.
fn assert_id_traits<T>()
where
    T: Copy + Eq + Ord + std::hash::Hash + Debug + Display + FromStr + Send + Sync + 'static,
{
}

/// What generic code may rely on for any `Id<K>`, knowing only `K: Kind`.
fn assert_generic_id_traits<K: Kind>() {
    fn check<T: Copy + Eq + Ord + std::hash::Hash + Debug + Display + FromStr>() {}
    check::<Id<K>>();
}

#[test]
fn ids_have_the_required_traits() {
    assert_id_traits::<ContentId>();
    assert_id_traits::<ChunkId>();
    assert_id_traits::<ChangesetId>();
    assert_id_traits::<TreeId>();
    assert_id_traits::<PatchId>();
    assert_id_traits::<ChangeId>();
}

#[test]
fn generic_code_needs_no_bound_beyond_kind() {
    assert_generic_id_traits::<TreeKind>();
}

#[test]
fn ids_are_exactly_a_hash_in_memory() {
    assert_eq!(size_of::<ContentId>(), 32);
    assert_eq!(size_of::<ChunkId>(), 32);
    assert_eq!(size_of::<ChangesetId>(), 32);
    assert_eq!(size_of::<TreeId>(), 32);
}

#[test]
fn each_kind_hashes_in_its_own_domain() {
    let bytes = b"same bytes, different kinds";
    assert_eq!(
        ContentId::of(bytes).hash(),
        Hash::of(Domain::Content, bytes)
    );
    assert_eq!(ChunkId::of(bytes).hash(), Hash::of(Domain::Chunk, bytes));
    assert_eq!(
        ChangesetId::of(bytes).hash(),
        Hash::of(Domain::Changeset, bytes)
    );
    assert_eq!(TreeId::of(bytes).hash(), Hash::of(Domain::Tree, bytes));
    assert_eq!(PatchId::of(bytes).hash(), Hash::of(Domain::Patch, bytes));
}

#[test]
fn from_hash_and_hash_round_trip() {
    let hash = Hash::of(Domain::Changeset, b"x");
    assert_eq!(ChangesetId::from_hash(hash).hash(), hash);
    assert_eq!(ChangesetId::from_hash(hash), ChangesetId::of(b"x"));
}

#[test]
fn display_is_the_plain_hex_of_the_hash() {
    let id = TreeId::of(b"t");
    assert_eq!(id.to_string(), id.hash().to_string());
}

#[test]
fn debug_names_the_kind() {
    let hex = "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85";
    assert_eq!(
        format!("{:?}", ContentId::of(b"abc")),
        format!("ContentId({hex})")
    );

    let cs = ChangesetId::of(b"abc");
    assert_eq!(format!("{cs:?}"), format!("ChangesetId({cs})"));
    let chunk = ChunkId::of(b"abc");
    assert_eq!(format!("{chunk:?}"), format!("ChunkId({chunk})"));
    let tree = TreeId::of(b"abc");
    assert_eq!(format!("{tree:?}"), format!("TreeId({tree})"));
}

#[test]
fn parse_round_trips_and_reports_hash_errors() {
    let id = ChangesetId::of(b"parse me");
    assert_eq!(id.to_string().parse::<ChangesetId>(), Ok(id));
    assert_eq!(
        "abc".parse::<ChangesetId>(),
        Err(ParseHashError::WrongLength(3))
    );
}

#[test]
#[allow(
    clippy::disallowed_types,
    reason = "checks that ids work as hash keys; only the set's size is read, never its order"
)]
fn ids_work_as_map_keys_and_sort_like_their_hashes() {
    use std::collections::HashSet;

    let ids: Vec<TreeId> = (0u8..20).map(|i| TreeId::of(&[i])).collect();

    let set: HashSet<TreeId> = ids.iter().copied().collect();
    assert_eq!(set.len(), ids.len());

    let sorted: Vec<TreeId> = ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut by_hash = ids.clone();
    by_hash.sort_by_key(TreeId::hash);
    assert_eq!(sorted, by_hash);
}

// Change ids: 16 random bytes, written in the letters `z` to `k` so they can't be mistaken
// for hashes. Hex digit `d` is written as the letter `'z' - d`.

#[test]
fn change_ids_display_in_reversed_letters() {
    let id = ChangeId::from_bytes([
        0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0xff,
    ]);
    assert_eq!(id.to_string(), "zyxwvutsrqponmlkzzzzzzzzzzzzzzkk");
    assert_eq!(
        format!("{id:?}"),
        "ChangeId(zyxwvutsrqponmlkzzzzzzzzzzzzzzkk)"
    );
    assert_eq!(id.as_bytes()[1], 0x23);
}

#[test]
fn change_ids_parse_back() {
    let id = ChangeId::from_bytes(*b"sixteen bytes!!!");
    assert_eq!(id.to_string().parse::<ChangeId>(), Ok(id));
    assert_eq!(
        "zzzz".parse::<ChangeId>(),
        Err(ParseChangeIdError::WrongLength(4))
    );
    // Hex digits, upper case and letters before `k` are not change-id letters.
    for (bad, position) in [("0", 0), ("Z", 5), ("j", 17), ("a", 31)] {
        let text = format!("{}{bad}{}", "z".repeat(position), "z".repeat(31 - position));
        assert_eq!(
            text.parse::<ChangeId>(),
            Err(ParseChangeIdError::InvalidChar { position }),
            "{text}"
        );
    }
    let text = format!("{}é", "z".repeat(30));
    assert_eq!(
        text.parse::<ChangeId>(),
        Err(ParseChangeIdError::InvalidChar { position: 30 })
    );
}
