//! Trees from untrusted bytes: the object a tree id names, flat or the root of a sharded
//! tree.
//!
//! `TreeRoot::from_bytes` must never panic, and a root it accepts must be in canonical form:
//! its bytes are the only encoding of its value. Its rollup, summed from untrusted sizes and
//! counts, must saturate rather than overflow. A flat tree it accepts fits in one object, so
//! building it gives these very bytes; a sharded root it accepts has pointers that carry more
//! than the flat limit of trees in entries, summed without overflow.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_types::id::TreeId;
use urd_types::object::Object;
use urd_types::shard::MapKind;
use urd_types::tree::{Entry, Rollup, Tree, TreeRoot};

fuzz_target!(|bytes: &[u8]| {
    let Ok(root) = TreeRoot::from_bytes(bytes) else {
        return;
    };
    assert_eq!(
        root.to_bytes(),
        bytes,
        "accepted bytes that aren't canonical"
    );
    assert_eq!(root.id(), TreeId::of(bytes));
    assert_eq!(TreeRoot::from_bytes(&root.to_bytes()).as_ref(), Ok(&root));
    match &root {
        TreeRoot::Flat(tree) => {
            assert_eq!(
                tree.id(),
                TreeId::of(bytes),
                "a flat tree built another way"
            );
            for (name, entry) in &tree.entries {
                assert_eq!(tree.get(name.as_str()), Some(entry));
            }
            assert_eq!(tree.rollup(), exact_rollup(tree));
            assert_eq!(root.rollup(), tree.rollup());
            assert_eq!(root.level(), 0);
        }
        TreeRoot::Sharded { level, pointers } => {
            assert!(pointers.len() >= 2);
            assert_eq!(root.level(), level.get());
            let clamp = |n: u128| u64::try_from(n).unwrap_or(u64::MAX);
            let sum = |part: fn(&Rollup) -> u64| {
                clamp(pointers.iter().map(|p| u128::from(part(&p.rollup))).sum())
            };
            let expected = Rollup {
                files: sum(|r| r.files),
                dirs: sum(|r| r.dirs),
                bytes: sum(|r| r.bytes),
            };
            assert_eq!(root.rollup(), expected);
            let size: u128 = pointers.iter().map(|p| u128::from(p.entries_size)).sum();
            assert!(
                size > MapKind::Tree.flat_limit() as u128,
                "accepted a sharded root that could be flat"
            );
        }
    }
});

/// The rollup computed without overflow, then clamped to `u64::MAX`. All the terms are
/// non-negative, so a sum that saturates at each step gives the same result.
fn exact_rollup(tree: &Tree) -> Rollup {
    let (mut files, mut dirs, mut bytes) = (0u128, 0u128, 0u128);
    for entry in tree.entries.values() {
        match *entry {
            Entry::File { size, .. } => {
                files += 1;
                bytes += u128::from(size);
            }
            Entry::Dir { rollup, .. } => {
                files += u128::from(rollup.files);
                dirs += 1 + u128::from(rollup.dirs);
                bytes += u128::from(rollup.bytes);
            }
            // A conflict counts as a file of no bytes.
            Entry::Conflict { .. } => files += 1,
        }
    }
    let clamp = |n: u128| u64::try_from(n).unwrap_or(u64::MAX);
    Rollup {
        files: clamp(files),
        dirs: clamp(dirs),
        bytes: clamp(bytes),
    }
}
