//! Inputs that once broke the merge, each kept as a test: the fuzzer found them.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

use urd_syntax::{Language, Merged, NotHandled, merge};

use crate::lines::parses;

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

/// Bytes that aren't UTF-8 split a word into several nodes with no space between them:
/// ours' word kept two of them that the base has too and theirs deleted, and the merge
/// dropped them. Its check counted the tokens of each node apart, and saw nothing lost;
/// counted in the whole text, the word ours added is gone, and the merge is not handled.
#[test]
fn nodes_with_no_space_between_them_make_one_token() {
    let base = b"\r \xff\xff\xffenu\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd\xbd;\xff\xff\xff\xff\xff\xff\xff\xff\xffone\n- ot\x0ew";
    let ours = b"- one\n- \xf4wo\xff\xff\xff\xff\n";
    let theirs = b"";
    assert_eq!(
        merge(Language::CommonLisp, base, ours, theirs),
        Merged::NotHandled(NotHandled::ChangeLost)
    );
    merges(Language::CommonLisp, base, ours, theirs);
}

/// The value of a C macro may end in blanks, which may stand nowhere else on its line: they
/// were cut from ours' macro with its line break, and went with the text that closes the
/// file, which the merge took from ours (where it was changed by those blanks), after
/// theirs' macro, between its name and its line break. The result didn't parse, and the
/// check of the result missed it: the parser supposed the line break, a token that no node
/// shows.
#[test]
fn blanks_that_end_a_macro_stay_with_it() {
    let base: &[u8] = b"#define LMIMHT 10\n";
    let ours: &[u8] = b"#define LIMIT : \n";
    let theirs: &[u8] = b"#define Lpressi0\n";
    for (ours, theirs, merged) in [
        (ours, theirs, &b"#define LIMIT : \n\n#define Lpressi0\n"[..]),
        (theirs, ours, &b"#define Lpressi0\n\n#define LIMIT : \n"[..]),
    ] {
        assert_eq!(
            merge(Language::C, base, ours, theirs),
            Merged::Clean(merged.to_vec())
        );
        assert!(parses(Language::C, merged));
    }
}
