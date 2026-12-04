//! Nodes of long lists of file changes from untrusted bytes.
//!
//! `FileChangeList::from_bytes` must never panic, and a node it accepts must be in canonical
//! form: its bytes are the only encoding of its value. It must also obey what one node shows
//! of the layout rule and of the rules of changesets, checked here again from the outside: it
//! is not empty, its items take at most the limit, its pointers are sorted and count
//! something, the cut rule ends it at its last item or not at all, and no changed path holds
//! the next one unless it is deleted.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_types::changeset::{self, FileChange, FileChangeList, FileChangePointer};
use urd_types::id::FileChangeListId;
use urd_types::object::Object;
use urd_types::shard::{Cutter, LIMIT, MapKind};

fuzz_target!(|bytes: &[u8]| {
    let Ok(node) = FileChangeList::from_bytes(bytes) else {
        return;
    };
    assert_eq!(
        node.to_bytes(),
        bytes,
        "accepted bytes that aren't canonical"
    );
    assert_eq!(node.id(), FileChangeListId::of(bytes));
    assert_eq!(
        FileChangeList::from_bytes(&node.to_bytes()).as_ref(),
        Ok(&node)
    );

    let items: Vec<(&[u8], usize)> = match &node {
        FileChangeList::Changes(changes) => {
            assert_eq!(node.level(), 0);
            let paths: Vec<_> = changes.iter().collect();
            for pair in paths.windows(2) {
                let [(outer, change), (inner, _)] = pair else {
                    unreachable!();
                };
                assert!(
                    **change == FileChange::Delete || !outer.is_ancestor_of(inner),
                    "accepted a change inside a changed path"
                );
            }
            changes
                .iter()
                .map(|(path, change)| {
                    (
                        path.as_str().as_bytes(),
                        changeset::file_change_size(path, change),
                    )
                })
                .collect()
        }
        FileChangeList::Pointers { level, pointers } => {
            assert_eq!(node.level(), level.get());
            assert!(pointers.is_sorted_by(|a, b| a.first < b.first));
            assert!(pointers.iter().all(|pointer| pointer.count >= 1));
            pointers
                .iter()
                .map(|pointer| {
                    (
                        pointer.first.as_str().as_bytes(),
                        FileChangePointer::size(pointer),
                    )
                })
                .collect()
        }
    };
    assert!(!items.is_empty(), "accepted an empty node");
    assert!(items.iter().map(|&(_, size)| size).sum::<usize>() <= LIMIT);
    let mut cutter = Cutter::new(MapKind::FileChanges, node.level());
    for (i, &(key, size)) in items.iter().enumerate() {
        let cut = cutter
            .push(key, size)
            .expect("every item of a node is bounded");
        assert!(
            !cut || i + 1 == items.len(),
            "accepted a cut before the last item"
        );
    }
});
