//! Changesets from untrusted bytes.
//!
//! `Changeset::from_bytes` must never panic. A changeset it accepts must be valid and in
//! canonical form (its bytes are the only encoding of its value), and everything a store or
//! a client then does with it (hash it, sign it, compare patches) must work.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_types::changeset::{Changeset, FileChanges, Person, Timestamp};
use urd_types::id::ChangesetId;
use urd_types::object::Object;
use urd_types::shard::ReadError;

fuzz_target!(|bytes: &[u8]| {
    let Ok(changeset) = Changeset::from_bytes(bytes) else {
        return;
    };
    assert_eq!(
        changeset.to_bytes(),
        bytes,
        "accepted bytes that aren't canonical"
    );
    assert_eq!(changeset.validate(), Ok(()));
    assert_eq!(changeset.id(), ChangesetId::of(bytes));
    assert_eq!(
        Changeset::from_bytes(&changeset.to_bytes()).as_ref(),
        Ok(&changeset)
    );

    // The signing bytes are the encoding of the same changeset without its signature,
    // which is itself a valid changeset.
    let unsigned = Changeset {
        signature: None,
        ..changeset.clone()
    };
    let signing_bytes = changeset.signing_bytes();
    assert_eq!(signing_bytes, unsigned.to_bytes());
    assert_eq!(Changeset::from_bytes(&signing_bytes), Ok(unsigned));

    // The patch id covers the file changes and nothing else, but the parents: a copy's
    // source is written by its parent's place among them.
    let mut only_changes = Changeset::new(
        Person {
            name: String::new(),
            email: String::new(),
        },
        Timestamp {
            millis: 0,
            offset_minutes: 0,
        },
    );
    only_changes.parents = changeset.parents.clone();
    only_changes.file_changes = changeset.file_changes.clone();
    // With nothing to read, an inline list has its patch id, a sharded one has none.
    let patch_id = changeset.patch_id(|_| None);
    assert_eq!(patch_id, only_changes.patch_id(|_| None));
    match &changeset.file_changes {
        FileChanges::Inline(_) => assert!(patch_id.is_ok()),
        FileChanges::Sharded(top) => assert_eq!(patch_id, Err(ReadError::Missing(top.hash()))),
    }
});
