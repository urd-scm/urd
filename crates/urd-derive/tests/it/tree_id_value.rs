//! The bytes of git's tree of a changeset, of what it keeps outside Urd's tree, and of the
//! key of the record of a directory's git id: fixed, since they are stored. Decoding refuses
//! whatever encoding does not write.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use common::{EMPTY_TREE, hex, kept_extra, oid};
use proptest::prelude::*;
use urd_derive::{
    Derived, GIT_TREE_PREFIX, GitTree, Kept, KeptDamage, KeptKey, KeptProblem, KeptValue, MAX_HELD,
    NoGitTree, git_tree_key,
};
use urd_types::Hash;
use urd_types::changeset::{Changeset, Person, Timestamp};
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::path::RepoPath;

const SUBMODULE: &str = "0123456789abcdef0123456789abcdef01234567";

fn bytes(text: &str) -> Vec<u8> {
    let text: String = text.split_whitespace().collect();
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

/// What a changeset keeps, made by applying `extra` to nothing.
fn kept(extra: std::collections::BTreeMap<String, Vec<u8>>) -> Kept {
    let mut changeset = Changeset::new(
        Person {
            name: "Ada".into(),
            email: "ada@example.com".into(),
        },
        Timestamp {
            millis: 0,
            offset_minutes: 0,
        },
    );
    changeset.extra = extra;
    Kept::default().after(&changeset).unwrap()
}

/// A submodule at `s` and the mode `100664` at `f`.
fn small_kept() -> Kept {
    kept(kept_extra(
        &[(b"s", Some(("160000", oid(SUBMODULE))))],
        &[("f", Some("100664"))],
    ))
}

/// The bytes of [`small_kept`].
const SMALL_KEPT: &str = "a2 00 81 a3 00 41 73 01 66 313630303030 02 54 \
     0123456789abcdef0123456789abcdef01234567 \
     01 81 a2 00 61 66 01 66 313030363634";

fn content() -> ContentId {
    ContentId::from_hash(Hash::from_bytes([7; 32]))
}

fn changeset_id() -> ChangesetId {
    ChangesetId::from_hash(Hash::from_bytes([9; 32]))
}

fn round_trip(value: &GitTree, expected: &str) {
    let written = value.to_bytes();
    assert_eq!(hex(&written), hex(&bytes(expected)), "{value:?}");
    assert_eq!(GitTree::from_bytes(&written).as_ref(), Some(value));
}

#[test]
fn what_is_kept_is_a_map_of_two_arrays_of_puts() {
    let kept = small_kept();
    assert_eq!(hex(&kept.to_bytes()), hex(&bytes(SMALL_KEPT)));
    assert_eq!(Kept::from_bytes(&kept.to_bytes()), Some(kept.clone()));
    assert_eq!(
        kept.outside().collect::<Vec<_>>(),
        [(b"s".as_slice(), "160000", oid(SUBMODULE))]
    );
    assert_eq!(kept.modes().collect::<Vec<_>>(), [("f", "100664")]);
    assert!(!kept.is_empty());

    // Nothing kept is the empty map.
    assert_eq!(Kept::default().to_bytes(), [0xa0]);
    assert_eq!(Kept::from_bytes(&[0xa0]), Some(Kept::default()));
}

#[test]
fn a_value_is_its_id_or_why_it_has_none_and_what_is_kept() {
    let empty = oid(EMPTY_TREE);
    let e = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let c = "0707070707070707070707070707070707070707070707070707070707070707";
    let x = "0909090909090909090909090909090909090909090909090909090909090909";
    round_trip(
        &GitTree {
            id: Ok(empty),
            kept: KeptValue::Nothing,
        },
        &format!("a1 00 54 {e}"),
    );
    round_trip(
        &GitTree {
            id: Ok(empty),
            kept: KeptValue::Held(small_kept()),
        },
        &format!("a2 00 54 {e} 02 {SMALL_KEPT}"),
    );
    round_trip(
        &GitTree {
            id: Ok(empty),
            kept: KeptValue::Stored(content()),
        },
        &format!("a2 00 54 {e} 03 58 20 {c}"),
    );
    round_trip(
        &GitTree {
            id: Err(NoGitTree::NoBlobId {
                path: RepoPath::new("d/f").unwrap(),
                content: content(),
            }),
            kept: KeptValue::Nothing,
        },
        &format!("a1 01 a3 00 00 01 63 642f66 02 58 20 {c}"),
    );
    round_trip(
        &GitTree {
            id: Err(NoGitTree::Clash {
                outside: b"s".to_vec(),
                path: RepoPath::new("s/x").unwrap(),
            }),
            kept: KeptValue::Held(small_kept()),
        },
        &format!("a2 01 a3 00 01 01 41 73 02 63 732f78 02 {SMALL_KEPT}"),
    );
    round_trip(
        &GitTree {
            id: Err(NoGitTree::Damaged {
                changeset: changeset_id(),
                damage: KeptDamage {
                    key: KeptKey::Modes,
                    problem: KeptProblem::Item(3),
                },
            }),
            kept: KeptValue::Nothing,
        },
        &format!("a1 01 a5 00 02 01 58 20 {x} 02 01 03 01 04 03"),
    );
    round_trip(
        &GitTree {
            id: Err(NoGitTree::Damaged {
                changeset: changeset_id(),
                damage: KeptDamage {
                    key: KeptKey::Outside,
                    problem: KeptProblem::Layout,
                },
            }),
            kept: KeptValue::Nothing,
        },
        &format!("a1 01 a4 00 02 01 58 20 {x} 02 00 03 00"),
    );
    for (problem, code) in [
        (KeptProblem::Order(0), "02"),
        (KeptProblem::NotKept(0), "03"),
        (KeptProblem::Nested(0), "04"),
    ] {
        round_trip(
            &GitTree {
                id: Err(NoGitTree::Damaged {
                    changeset: changeset_id(),
                    damage: KeptDamage {
                        key: KeptKey::Outside,
                        problem,
                    },
                }),
                kept: KeptValue::Nothing,
            },
            &format!("a1 01 a5 00 02 01 58 20 {x} 02 00 03 {code} 04 00"),
        );
    }
    round_trip(
        &GitTree {
            id: Err(NoGitTree::Collision { path: Vec::new() }),
            kept: KeptValue::Nothing,
        },
        "a1 01 a2 00 03 01 40",
    );
}

#[test]
fn the_record_of_a_directory_is_keyed_by_its_tree() {
    let tree = TreeId::from_hash(Hash::from_bytes([5; 32]));
    let key = git_tree_key(tree);
    assert_eq!(GIT_TREE_PREFIX, b"tree/git/1/");
    assert_eq!(key, [GIT_TREE_PREFIX, &[5; 32]].concat());
    assert_eq!(<GitTree as Derived>::NAME, "git-tree");
    assert_eq!(<GitTree as Derived>::VERSION, 1);
}

#[test]
fn decoding_refuses_what_is_not_written() {
    let e = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let c = "0707070707070707070707070707070707070707070707070707070707070707";
    let x = "0909090909090909090909090909090909090909090909090909090909090909";
    let refused = [
        // Not canonical CBOR, or not a map.
        String::new(),
        "ff".to_owned(),
        format!("a1 00 54 {e} 00"),
        format!("81 54 {e}"),
        "a0".to_owned(),
        // An id and why it has none; an id of 19 bytes; an unknown key.
        format!("a2 00 54 {e} 01 a2 00 03 01 40"),
        "a1 00 53 4b825dc642cb6eb9a060e54bf8d69288fbee49".to_owned(),
        format!("a2 00 54 {e} 04 00"),
        // What is kept both held and stored; held empty; a content id of 31 bytes.
        format!("a3 00 54 {e} 02 {SMALL_KEPT} 03 58 20 {c}"),
        format!("a2 00 54 {e} 02 a0"),
        format!("a2 00 54 {e} 03 58 1f {}", &c[..62]),
        // Damage with what is kept.
        format!("a2 01 a4 00 02 01 58 20 {x} 02 00 03 00 02 {SMALL_KEPT}"),
        // Damage of a layout with an index; of an item without one; an unknown key of
        // `extra`, problem, or case.
        format!("a1 01 a5 00 02 01 58 20 {x} 02 00 03 00 04 00"),
        format!("a1 01 a4 00 02 01 58 20 {x} 02 00 03 01"),
        format!("a1 01 a5 00 02 01 58 20 {x} 02 02 03 01 04 00"),
        format!("a1 01 a5 00 02 01 58 20 {x} 02 00 03 05 04 00"),
        "a1 01 a2 00 04 01 40".to_owned(),
        // A path that is not a path.
        format!("a1 01 a3 00 00 01 64 612f2f62 02 58 20 {c}"),
        "a1 01 a3 00 01 01 40 02 61 73".to_owned(),
        // A field of the wrong type.
        format!("a1 01 a3 00 00 01 43 642f66 02 58 20 {c}"),
        "a1 01 a2 00 03 01 60".to_owned(),
    ];
    for text in refused {
        assert_eq!(GitTree::from_bytes(&bytes(&text)), None, "{text}");
    }

    // What is kept, held past the most a value holds, is refused: it is stored apart.
    let large = large_kept();
    assert!(large.to_bytes().len() > MAX_HELD);
    let value = [bytes(&format!("a2 00 54 {e} 02")), large.to_bytes()].concat();
    assert_eq!(GitTree::from_bytes(&value), None);
}

/// What is kept in more than [`MAX_HELD`] bytes: many submodules.
fn large_kept() -> Kept {
    let paths: Vec<Vec<u8>> = (0..40)
        .map(|i| format!("mod/s{i:03}").into_bytes())
        .collect();
    let changes: Vec<_> = paths
        .iter()
        .map(|path| (path.as_slice(), Some(("160000", oid(SUBMODULE)))))
        .collect();
    kept(kept_extra(&changes, &[]))
}

#[test]
fn decoding_what_is_kept_refuses_what_is_not_written() {
    let s = SUBMODULE;
    let refused = [
        // Not a map, an unknown key, an empty array, an array of nothing but changes.
        "80".to_owned(),
        "a1 02 81 a1 00 41 73".to_owned(),
        "a1 00 80".to_owned(),
        "a1 01 80".to_owned(),
        // A removal, which what is kept never holds.
        "a1 00 81 a1 00 41 73".to_owned(),
        "a1 01 81 a1 00 61 66".to_owned(),
        // Out of order, and twice.
        format!(
            "a1 00 82 a3 00 41 74 01 66 313630303030 02 54 {s} \
             a3 00 41 73 01 66 313630303030 02 54 {s}"
        ),
        format!(
            "a1 00 82 a3 00 41 73 01 66 313630303030 02 54 {s} \
             a3 00 41 73 01 66 313630303030 02 54 {s}"
        ),
        // One below the other.
        format!(
            "a1 00 82 a3 00 41 73 01 66 313630303030 02 54 {s} \
             a3 00 43 732f74 01 66 313630303030 02 54 {s}"
        ),
        // Modes out of order, and twice.
        "a1 01 82 a2 00 61 67 01 66 313030363634 a2 00 61 66 01 66 313030363634".to_owned(),
        "a1 01 82 a2 00 61 66 01 66 313030363634 a2 00 61 66 01 66 313030363634".to_owned(),
        // A mode git writes; a mode of a gitlink in the modes.
        "a1 01 81 a2 00 61 66 01 66 313030363434".to_owned(),
        "a1 01 81 a2 00 61 66 01 66 313630363634".to_owned(),
        // A path of the modes that is not a path.
        "a1 01 81 a2 00 62 2f66 01 66 313030363634".to_owned(),
    ];
    for text in refused {
        assert_eq!(Kept::from_bytes(&bytes(&text)), None, "{text}");
    }
}

proptest! {
    /// Any value written reads back as itself, and its bytes are those it was read from.
    #[test]
    fn any_value_reads_back(
        id in proptest::option::of(any::<[u8; 20]>()),
        why in 0..4u8,
        index in any::<u32>(),
        held in any::<bool>(),
        stored in any::<bool>(),
    ) {
        let id = match id {
            Some(sha1) => Ok(urd_git::oid::Oid::from_sha1(sha1)),
            None => Err(match why {
                0 => NoGitTree::NoBlobId {
                    path: RepoPath::new("a/b").unwrap(),
                    content: content(),
                },
                1 => NoGitTree::Clash {
                    outside: vec![0xff, b'/', b'x'],
                    path: RepoPath::new("a").unwrap(),
                },
                2 => NoGitTree::Damaged {
                    changeset: changeset_id(),
                    damage: KeptDamage {
                        key: KeptKey::Outside,
                        problem: KeptProblem::Nested(u64::from(index)),
                    },
                },
                _ => NoGitTree::Collision { path: b"a/\xff".to_vec() },
            }),
        };
        let damaged = matches!(id, Err(NoGitTree::Damaged { .. }));
        let kept = match (damaged, held, stored) {
            (true, ..) | (false, false, false) => KeptValue::Nothing,
            (false, true, _) => KeptValue::Held(small_kept()),
            (false, false, true) => KeptValue::Stored(content()),
        };
        let value = GitTree { id, kept };
        let written = value.to_bytes();
        prop_assert_eq!(GitTree::from_bytes(&written), Some(value));
    }
}
