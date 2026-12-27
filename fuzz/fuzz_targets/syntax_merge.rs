//! Three-way merges of untrusted source files by their syntax trees.
//!
//! `merge` must never panic, for any language and any bytes, and what it answers must obey
//! its laws: when a side is unchanged or both sides agree, the merge is clean and takes
//! the side that changed; a clean merge of inputs that parse without error with the
//! language's grammar parses without error too, and any clean merge keeps what each side
//! added: no token (a run of letters, digits and `_`, or any other
//! byte that isn't a space) appears fewer times than a side has more of it than the base,
//! nor more times than both sides have together; a merge with conflicts has at least one,
//! and never two pieces of text in a row.
//!
//! The input is one byte that chooses the language (its value modulo the number of
//! languages built here, in the order of `Language::ALL`), then the three files, base,
//! ours and theirs, split at the first two pairs of NUL bytes.

#![no_main]

use std::collections::BTreeMap;

use libfuzzer_sys::fuzz_target;
use urd_syntax::{Chunk, Language, Merged, merge};

fuzz_target!(|bytes: &[u8]| {
    let Some((&choice, rest)) = bytes.split_first() else {
        return;
    };
    let built: Vec<Language> = Language::ALL
        .iter()
        .copied()
        .filter(|language| language.is_built())
        .collect();
    let language = built[usize::from(choice) % built.len()];
    let (base, rest) = split(rest);
    let (ours, theirs) = split(rest);

    let merged = merge(language, base, ours, theirs);
    if ours == theirs || base == theirs {
        assert_eq!(merged, Merged::Clean(ours.to_vec()));
        return;
    }
    if base == ours {
        assert_eq!(merged, Merged::Clean(theirs.to_vec()));
        return;
    }
    match &merged {
        Merged::Clean(result) => {
            let inputs_parse = [base, ours, theirs]
                .into_iter()
                .all(|input| parses(language, input));
            assert!(
                !inputs_parse || parses(language, result),
                "{}: the clean merge doesn't parse:\n{}",
                language.name(),
                String::from_utf8_lossy(result)
            );
            keeps_both_sides(base, ours, theirs, result);
        }
        Merged::Conflicts(conflicted) => {
            assert!(conflicted.conflicts().next().is_some(), "no conflict");
            let texts_in_a_row = conflicted
                .chunks()
                .windows(2)
                .any(|pair| matches!(pair, [Chunk::Text(_), Chunk::Text(_)]));
            assert!(!texts_in_a_row, "two pieces of text in a row");
        }
        Merged::NotHandled(_) => {}
    }
});

/// The bytes before the first pair of NUL bytes, and those after it; all of them and none
/// if there is no such pair.
fn split(bytes: &[u8]) -> (&[u8], &[u8]) {
    match bytes.windows(2).position(|pair| pair == b"\0\0") {
        Some(at) => (&bytes[..at], &bytes[at + 2..]),
        None => (bytes, &[]),
    }
}

/// Whether the language's grammar parses a file without error.
fn parses(language: Language, file: &[u8]) -> bool {
    let Some(grammar) = language.grammar() else {
        return false;
    };
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&grammar)
        .expect("a grammar of this build");
    parser
        .parse(file, None)
        .is_some_and(|tree| !tree.root_node().has_error())
}

/// The count of each token of a file.
fn tokens(file: &[u8]) -> BTreeMap<&[u8], i64> {
    let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || !byte.is_ascii();
    let mut counts = BTreeMap::new();
    let mut at = 0;
    while at < file.len() {
        if file[at].is_ascii_whitespace() {
            at += 1;
            continue;
        }
        let start = at;
        at += 1;
        if word(file[start]) {
            while at < file.len() && word(file[at]) {
                at += 1;
            }
        }
        *counts.entry(&file[start..at]).or_insert(0) += 1;
    }
    counts
}

/// Checks that each token of the result appears at least as many times as a side has
/// more of it than the base, and at most as many as both sides have together.
fn keeps_both_sides(base: &[u8], ours: &[u8], theirs: &[u8], result: &[u8]) {
    let [base, ours, theirs, result] = [base, ours, theirs, result].map(tokens);
    let count = |counts: &BTreeMap<&[u8], i64>, token: &[u8]| -> i64 {
        counts.get(token).copied().unwrap_or(0)
    };
    for token in base
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .chain(result.keys())
    {
        let (b, o, t, r) = (
            count(&base, token),
            count(&ours, token),
            count(&theirs, token),
            count(&result, token),
        );
        let token = String::from_utf8_lossy(token);
        assert!(
            r >= (o - b).max(t - b),
            "{token:?}: {r} in the result, {b} in the base, {o} in ours, {t} in theirs"
        );
        assert!(
            r <= o + t,
            "{token:?}: {r} in the result, {b} in the base, {o} in ours, {t} in theirs"
        );
    }
}
