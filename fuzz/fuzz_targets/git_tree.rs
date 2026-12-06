//! Trees of git from untrusted bytes.
//!
//! Reading the entries of a tree must never panic, and must keep the law: entries read
//! without an error are written back to the very bytes they were read from, and reading
//! stops at the first error. Every entry read can be made again. `check` must never panic,
//! and a tree it finds regular is the tree `build` makes of the same entries: sorted in
//! git's order, with canonical modes. `build` must never panic either, whatever the names,
//! and what it builds is regular.

#![no_main]

use std::cmp::Ordering;

use libfuzzer_sys::fuzz_target;
use urd_git::tree::{self, Entry, build, check, entries, order};

fuzz_target!(|bytes: &[u8]| {
    let read: Vec<_> = entries(bytes).collect();
    if let Some(at) = read.iter().position(Result::is_err) {
        assert_eq!(at, read.len() - 1, "an entry read after an error");
        assert_eq!(tree::parse(bytes), Err(read[at].unwrap_err()));
        return;
    }
    let entries: Vec<Entry<'_>> = read.into_iter().map(Result::unwrap).collect();
    assert_eq!(
        tree::write(&entries),
        bytes,
        "accepted bytes it does not give back"
    );
    for entry in &entries {
        let again = Entry::new(entry.mode().as_bytes(), entry.name(), entry.oid()).unwrap();
        assert_eq!(&again, entry);
    }

    let found = check(&entries);
    for irregularity in &found {
        assert!(irregularity.index() < entries.len());
    }
    if found.is_empty() {
        for pair in entries.windows(2) {
            assert_eq!(order(&pair[0], &pair[1]), Ordering::Less);
        }
    }

    // Whatever the entries, `build` sorts them without a panic, and what it builds is
    // regular; a regular tree is built again to its own bytes.
    let kinds: Option<Vec<_>> = entries.iter().map(|e| e.mode().kind()).collect();
    let Some(kinds) = kinds else {
        assert!(!found.is_empty());
        return;
    };
    let built = build(
        entries
            .iter()
            .zip(kinds)
            .rev()
            .map(|(e, kind)| (kind, e.name(), e.oid())),
    );
    if let Ok(built) = &built {
        assert_eq!(check(&tree::parse(built).unwrap()), []);
    }
    if found.is_empty() {
        assert_eq!(
            built.as_deref(),
            Ok(bytes),
            "a regular tree not built again"
        );
    }
});
