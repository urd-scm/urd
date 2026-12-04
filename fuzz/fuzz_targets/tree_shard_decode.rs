//! Tree shards from untrusted bytes: the nodes of a large directory below its root.
//!
//! `TreeShard::from_bytes` must never panic, and a shard it accepts must be in canonical form:
//! its bytes are the only encoding of its value. It must also obey what one shard shows of
//! the layout rule, checked here again from the outside: it is not empty, its items take at
//! most the limit, its pointers are sorted and count something, and the cut rule ends it at
//! its last item or not at all.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_types::id::TreeShardId;
use urd_types::object::Object;
use urd_types::shard::{Cutter, LIMIT, MapKind};
use urd_types::tree::{self, TreePointer, TreeShard};

fuzz_target!(|bytes: &[u8]| {
    let Ok(shard) = TreeShard::from_bytes(bytes) else {
        return;
    };
    assert_eq!(
        shard.to_bytes(),
        bytes,
        "accepted bytes that aren't canonical"
    );
    assert_eq!(shard.id(), TreeShardId::of(bytes));
    assert_eq!(
        TreeShard::from_bytes(&shard.to_bytes()).as_ref(),
        Ok(&shard)
    );

    let items: Vec<(&[u8], usize)> = match &shard {
        TreeShard::Entries(entries) => {
            assert_eq!(shard.level(), 0);
            entries
                .iter()
                .map(|(name, entry)| (name.as_str().as_bytes(), tree::entry_size(name, entry)))
                .collect()
        }
        TreeShard::Pointers { level, pointers } => {
            assert_eq!(shard.level(), level.get());
            assert!(pointers.is_sorted_by(|a, b| a.first < b.first));
            assert!(pointers.iter().all(|pointer| pointer.count >= 1));
            pointers
                .iter()
                .map(|pointer| {
                    (
                        pointer.first.as_str().as_bytes(),
                        TreePointer::size(pointer),
                    )
                })
                .collect()
        }
    };
    assert!(!items.is_empty(), "accepted an empty shard");
    assert!(items.iter().map(|&(_, size)| size).sum::<usize>() <= LIMIT);
    let mut cutter = Cutter::new(MapKind::Tree, shard.level());
    for (i, &(key, size)) in items.iter().enumerate() {
        let cut = cutter
            .push(key, size)
            .expect("every item of a shard is bounded");
        assert!(
            !cut || i + 1 == items.len(),
            "accepted a cut before the last item"
        );
    }
});
