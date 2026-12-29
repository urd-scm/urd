//! Laws of `unified`, checked on generated files with a small reader of the format.
//!
//! The reader (`unified_reader/`) applies a diff to the old file, which must give the new
//! file byte for byte, and checks every number of every header, the order of the hunks,
//! the context at their ends and between their changes, and the counts of added and
//! removed lines. It is checked itself on the hand-written cases, and on diffs broken on
//! purpose.
//!
//! Files are made of lines drawn from a tiny alphabet, so that changes are many and close:
//! some lines end with `\r\n`, some look like the lines of a diff, and the last line may
//! lack its newline. Pairs of files are either unrelated or one is an edited copy of the
//! other. Short runs of arbitrary bytes check that nothing panics.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use crate::unified_cases;
use crate::unified_reader;

use proptest::collection::vec;
use proptest::prelude::*;
use unified_cases::CASES;
use unified_reader::{apply, check, read};

/// What a line holds before its newline. `a\r` makes a line that ends with `\r\n`; the
/// last three look like the lines of a diff.
const BODIES: [&[u8]; 9] = [
    b"a",
    b"b",
    b"c",
    b"a\r",
    b"",
    b"  b",
    b"-a",
    b"\\ No newline at end of file",
    b"@@ -1 +1 @@",
];

/// The file made of the lines `picks` (indexes into [`BODIES`]), with or without a
/// newline after the last one.
fn build(picks: &[usize], final_newline: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    for &pick in picks {
        bytes.extend_from_slice(BODIES[pick]);
        bytes.push(b'\n');
    }
    if !final_newline {
        bytes.pop();
    }
    bytes
}

/// An edit of a list of lines: at a position, delete some lines, insert others.
type Edit = (usize, usize, Vec<usize>);

fn edits() -> impl Strategy<Value = Vec<Edit>> {
    vec(
        (any::<usize>(), 0usize..3, vec(0..BODIES.len(), 0..3)),
        0..6,
    )
}

/// `picks` with the edits applied one after the other.
fn edited(picks: &[usize], edits: &[Edit]) -> Vec<usize> {
    let mut out = picks.to_vec();
    for (pos, delete, insert) in edits {
        let pos = pos % (out.len() + 1);
        let end = (pos + delete).min(out.len());
        out.splice(pos..end, insert.iter().copied());
    }
    out
}

fn picks() -> impl Strategy<Value = Vec<usize>> {
    vec(0..BODIES.len(), 0..32)
}

/// A file of the tiny alphabet.
fn text() -> impl Strategy<Value = Vec<u8>> {
    (picks(), any::<bool>()).prop_map(|(picks, final_newline)| build(&picks, final_newline))
}

/// A file and an edited copy of it.
fn related() -> impl Strategy<Value = (Vec<u8>, Vec<u8>)> {
    (picks(), any::<bool>(), edits(), any::<bool>()).prop_map(
        |(picks, before_newline, edits, after_newline)| {
            (
                build(&picks, before_newline),
                build(&edited(&picks, &edits), after_newline),
            )
        },
    )
}

/// Short runs of bytes in which newlines and carriage returns are common.
fn line_soup() -> impl Strategy<Value = Vec<u8>> {
    vec(prop::sample::select(&b"ab\n\r\xff"[..]), 0..32)
}

/// A context: mostly small, so that the hunks join and part often; sometimes the largest.
fn context() -> impl Strategy<Value = u32> {
    prop_oneof![
        6 => 0u32..5,
        1 => Just(u32::MAX),
        1 => any::<u32>(),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn diff_of_related_files((before, after) in related(), context in context()) {
        check(&before, &after, context);
        check(&after, &before, context);
    }

    #[test]
    fn diff_of_unrelated_files(before in text(), after in text(), context in context()) {
        check(&before, &after, context);
    }

    #[test]
    fn diff_of_line_soup(before in line_soup(), after in line_soup(), context in context()) {
        check(&before, &after, context);
    }

    #[test]
    fn diff_of_any_bytes(
        before in vec(any::<u8>(), 0..64),
        after in vec(any::<u8>(), 0..64),
        context in context(),
    ) {
        check(&before, &after, context);
    }
}

#[test]
fn the_reader_applies_every_hand_written_case() {
    for case in CASES {
        let hunks = read(case.diff).unwrap();
        assert_eq!(
            apply(case.before, &hunks).unwrap(),
            case.after,
            "{}",
            case.what
        );
        check(case.before, case.after, case.context);
    }
}

/// Why the reader refuses `diff` as a diff of `old`.
fn refusal(old: &[u8], diff: &[u8]) -> String {
    match read(diff) {
        Ok(hunks) => apply(old, &hunks).map(|_| ()).unwrap_err(),
        Err(why) => why,
    }
}

#[test]
fn the_reader_refuses_what_the_format_does_not_allow() {
    let old = b"1\n2\n3\n4\n5\n";
    // A correct diff first, so that each refusal below is for its own fault.
    let good = b"@@ -2,3 +2,3 @@\n 2\n-3\n+x\n 4\n";
    assert_eq!(
        apply(old, &read(good).unwrap()).unwrap(),
        b"1\n2\nx\n4\n5\n"
    );

    for (diff, why) in [
        (&b"@@ -2,3 +2,3 @@\n 2\n-3\n+x\n"[..], "ends inside a hunk"),
        (b"@@ -2,2 +2,3 @@\n 2\n-3\n+x\n 4\n", "more lines than"),
        (b"@@ -2,3 +2,3 @@\n 2\n-3\n+x\n 4\n 5\n", "not a header"),
        (
            b"@@ -2,3 +2,3 @@\n 2\n-3\n+x\n 4",
            "doesn't end with a newline",
        ),
        (b"@@ -2,3 +2,3 @@\n 2\n*3\n+x\n 4\n", "a line of a hunk"),
        (b"@@ -02,3 +2,3 @@\n 2\n-3\n+x\n 4\n", "not a number"),
        (b"@@ -+2,3 +2,3 @@\n 2\n-3\n+x\n 4\n", "not a number"),
        (b"@@ -2,3 +2,3 @@ x\n 2\n-3\n+x\n 4\n", "not a header"),
        (b"@@ -3,1 +3,1 @@\n-3\n+x\n", "`,1` is written"),
        // The numbers of the old file are where the lines are.
        (
            b"@@ -1,3 +1,3 @@\n 2\n-3\n+x\n 4\n",
            "line 1 of the old file",
        ),
        (b"@@ -0 +0 @@\n-1\n+x\n", "starts at line 0"),
        (b"@@ -9 +9 @@\n-9\n+x\n", "a hunk at line 8"),
        // An insertion after line 2 is `-2,0`: `-3,0` comes after line 3.
        (
            b"@@ -3,0 +3 @@\n+x\n",
            "starts at line 3 of the new file, not 4",
        ),
        // The numbers of the new file count the lines written so far.
        (
            b"@@ -2,3 +3,3 @@\n 2\n-3\n+x\n 4\n",
            "starts at line 3 of the new file",
        ),
        (b"@@ -2,0 +2 @@\n+x\n", "starts at line 2 of the new file"),
        // Hunks in order, apart.
        (
            b"@@ -4 +4 @@\n-4\n+y\n@@ -2 +2 @@\n-2\n+x\n",
            "a hunk at line 1, after line 4",
        ),
        // A line without a newline is the last line.
        (
            b"@@ -1,2 +1,2 @@\n-1\n+x\n\\ No newline at end of file\n 2\n",
            "a line after a line without a newline",
        ),
        (
            b"@@ -5 +5 @@\n-5\n\\ No newline at end of file\n+x\n",
            "line 5 of the old file is not 5",
        ),
        (
            b"@@ -5 +5 @@\n-5\n+x\n\\ No newline at end of file\n\\ No newline at end of file\n",
            "not a header",
        ),
    ] {
        let refusal = refusal(old, diff);
        assert!(
            refusal.contains(why),
            "{}: {refusal}, not {why}",
            diff.escape_ascii()
        );
    }
}
