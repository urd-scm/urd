//! Inputs that once broke the merge, each kept as a test: the fuzzer found them.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

use urd_syntax::{Language, Merged, merge};

/// Answers a merge both ways round, which must not panic; a merge with conflicts has one.
fn merges(language: Language, base: &[u8], ours: &[u8], theirs: &[u8]) {
    for (ours, theirs) in [(ours, theirs), (theirs, ours)] {
        if let Merged::Conflicts(conflicted) = merge(language, base, ours, theirs) {
            assert!(conflicted.conflicts().next().is_some());
        }
    }
}

/// A node of spaces only at the end of a list (Markdown here) stood past the end of the
/// list's text, and the text after it was cut backwards.
#[test]
fn a_node_of_spaces_only_at_the_end_of_a_list() {
    merges(
        Language::Markdown,
        b"- one\n- two\n",
        b"- on$$$$$zzzzzzzzzzzz\x00#!/bin/sh\n\nbuild() {\n\tmake all\n}\n",
        b"#!/bin/sh\n\nbuild() {\n\tzzzzzzzzzzzzzzzzzzzmake all\n}\n\nczzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$$lean() {\n\tmake clean\n}\n\x00\x00#!/bin/sh\n\nbuild() {\n\tmake all\n}\n\ncheck() {$$$$$$$$$$$$$$$e\n- two\n\x00\x00\x00\x00ree\n\x00\x00- !one\n\tmake\n- two\n-  testfour\n\n}\n",
    );
}
