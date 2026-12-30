//! Conflicts from untrusted bytes.
//!
//! `Conflict::from_bytes` must never panic, and refuses more bytes than a conflict takes
//! before it reads them. A conflict it accepts follows the rules of conflicts (its kind fits
//! the files it names, its sides differ from each other and from the base) and is in
//! canonical form: its bytes are the only encoding of its value, and its id their hash.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_types::conflict::{Conflict, MAX_LEN, SIDES};
use urd_types::id::ConflictId;
use urd_types::object::{Object, ObjectError};

fuzz_target!(|bytes: &[u8]| {
    let conflict = match Conflict::from_bytes(bytes) {
        Ok(conflict) => conflict,
        Err(ObjectError::Malformed("conflict length")) => {
            assert!(
                bytes.len() > MAX_LEN,
                "refused {} bytes as too many",
                bytes.len()
            );
            return;
        }
        Err(_) => return,
    };
    assert!(bytes.len() <= MAX_LEN);
    assert_eq!(
        conflict.to_bytes(),
        bytes,
        "accepted bytes that aren't canonical"
    );
    assert_eq!(conflict.validate(), Ok(()));
    assert_eq!(conflict.sides.len(), SIDES);
    assert_eq!(conflict.id(), ConflictId::of(bytes));
    assert_eq!(
        Conflict::new(
            conflict.kind,
            conflict.base,
            conflict.ours(),
            conflict.theirs()
        ),
        conflict
    );
});
