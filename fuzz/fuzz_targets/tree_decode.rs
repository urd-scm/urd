//! Trees from untrusted bytes.
//!
//! `Tree::from_bytes` must never panic, and a tree it accepts must be in canonical form: its
//! bytes are the only encoding of its value. Its rollup, summed from untrusted sizes and
//! counts, must saturate rather than overflow.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_types::id::TreeId;
use urd_types::object::Object;
use urd_types::tree::{Entry, Rollup, Tree};

fuzz_target!(|bytes: &[u8]| {
    let Ok(tree) = Tree::from_bytes(bytes) else {
        return;
    };
    assert_eq!(
        tree.to_bytes(),
        bytes,
        "accepted bytes that aren't canonical"
    );
    assert_eq!(tree.id(), TreeId::of(bytes));
    assert_eq!(Tree::from_bytes(&tree.to_bytes()).as_ref(), Ok(&tree));
    for (name, entry) in &tree.entries {
        assert_eq!(tree.get(name.as_str()), Some(entry));
    }
    assert_eq!(tree.rollup(), exact_rollup(&tree));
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
        }
    }
    let clamp = |n: u128| u64::try_from(n).unwrap_or(u64::MAX);
    Rollup {
        files: clamp(files),
        dirs: clamp(dirs),
        bytes: clamp(bytes),
    }
}
